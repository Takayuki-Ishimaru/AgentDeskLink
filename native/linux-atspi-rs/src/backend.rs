use crate::display::Displays;
use crate::ffi::{Atspi, EventWatch, Interface, Node, State, States, MAX_FOCUSED};
use crate::identity::ProcessIdentity;
use crate::labels::{consequential, sensitive};
use crate::protocol::{Act, Action, Direction, Error, Mode, Policy, Request, Result, MAX_TEXT};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

const MAX_ELEMENTS: usize = 1000;
const MAX_TARGETS: usize = 32;
const MAX_SESSIONS: usize = 32;
const MAX_REPLY: usize = 60_000;
const WALK_DEADLINE: Duration = Duration::from_millis(3500);
const FOCUS_DEADLINE: Duration = Duration::from_secs(2);
const READBACK: Duration = Duration::from_millis(400);
const SETTLE_QUIET: Duration = Duration::from_millis(150);
const SETTLE_CAP: Duration = Duration::from_millis(600);
const SETTLE_GRACE: Duration = Duration::from_millis(450);
const SETTLE_INTERVAL: Duration = Duration::from_millis(20);
const WINDOW_ROLES: &[&str] = &["frame", "dialog", "window", "filler"];
const PUBLIC_ROLES: &[&str] = &[
    "button",
    "textbox",
    "checkbox",
    "radio",
    "combobox",
    "option",
    "listitem",
    "link",
    "tab",
    "menuitem",
    "slider",
    "spinbutton",
];
const CLICK_ROLES: &[&str] = &[
    "button", "link", "menuitem", "tab", "option", "listitem", "treeitem", "checkbox", "radio",
];
const SELECT_ROLES: &[&str] = &[
    "option", "listitem", "tab", "treeitem", "menuitem", "row", "cell",
];
const SELECT_CONTAINERS: &[&str] = &[
    "combobox", "list", "listbox", "tablist", "menu", "table", "tree",
];
const OPTION_ATSPI_ROLES: &[&str] = &[
    "menu item",
    "list item",
    "page tab",
    "tree item",
    "table row",
    "list row",
];

pub struct Backend {
    atspi: Atspi,
    app_id: String,
    app_path: PathBuf,
    all_apps: bool,
    targets: HashMap<String, Target>,
    sessions: HashMap<String, Session>,
    gtk4: HashMap<usize, (Node, bool)>,
    events: Option<EventWatch>,
}

#[derive(Clone)]
struct Target {
    id: String,
    application_id: String,
    pid: u32,
    identity: ProcessIdentity,
    app: Node,
    window: Node,
}

struct Session {
    target: String,
    revision: u64,
    previous: Vec<Value>,
    handles: HashMap<String, Handle>,
    ids: HashMap<usize, String>,
    counter: u64,
    stale: bool,
    focus: Option<FocusRecord>,
}

/// A complete answer to "which nodes of the window have the focused state", and the
/// application's count of focus events just before that answer was collected.
#[derive(Clone)]
struct FocusRecord {
    nodes: Vec<Node>,
    events: Option<u64>,
}

#[derive(Clone)]
struct Handle {
    node: Node,
    role: &'static str,
    atspi_role: String,
    name: String,
    raw_name: String,
    accessible_id: String,
    enabled: bool,
    sensitive: bool,
    editable: bool,
    read_only: bool,
}

type Focus = (Vec<(u32, String, String)>, Vec<(String, String, String)>);

/// How the focused elements of the target window were established before an action,
/// so that the check after it can use the same evidence.
enum FocusProof {
    /// The application answered a query for its focused descendants.
    Query(FocusRecord),
    /// The last snapshot saw every node; these held the focus then, still hold it,
    /// and the application reported no focus change in between.
    Tracked(FocusRecord),
    /// Every node of the window was visited.
    Walk,
}

impl Backend {
    pub fn new(atspi: Atspi, app_id: String, app_path: PathBuf, all_apps: bool) -> Self {
        let app_path = app_path.canonicalize().unwrap_or(app_path);
        Self {
            atspi,
            app_id,
            app_path,
            all_apps,
            targets: HashMap::new(),
            sessions: HashMap::new(),
            gtk4: HashMap::new(),
            events: None,
        }
    }

    pub fn dispatch(&mut self, policy: &Policy, request: Request<'_>) -> Result<Value> {
        match request {
            Request::Discover => self.discover(policy.active()),
            Request::Open { target, mode } => self.open(target, mode),
            Request::Snapshot { target, session } => self.snapshot(target, session),
            Request::Close { target, session } => self.close(target, session),
            Request::Act(request) => self.act(policy, request),
        }
    }

    fn apps(&self) -> Result<Vec<Node>> {
        Ok(self
            .atspi
            .desktop()
            .ok_or_else(|| {
                Error::new(
                    "E_ATSPI_UNAVAILABLE",
                    "the accessibility desktop is unavailable",
                )
            })?
            .children(MAX_ELEMENTS as i32)
            .collect())
    }

    fn discover(&mut self, policy_active: bool) -> Result<Value> {
        self.atspi.pump();
        let mut seen = HashMap::new();
        let mut records = Vec::new();
        let apps = self.apps()?;
        self.gtk4
            .retain(|key, _| apps.iter().any(|app| app.key() == *key));
        let displays = Displays::current();
        'apps: for app in apps {
            let app_name = app.name().unwrap_or_default();
            if !self.all_apps && app_name != self.app_id {
                continue;
            }
            let Some(pid) = app.process_id() else {
                continue;
            };
            let Some(identity) = ProcessIdentity::read(pid) else {
                continue;
            };
            if !self.all_apps && identity.executable != self.app_path {
                continue;
            }
            let application_id = if self.all_apps {
                let id = if app_name.is_empty() {
                    identity
                        .executable
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                } else {
                    app_name
                };
                id.chars().take(128).collect()
            } else {
                self.app_id.clone()
            };
            for window in children(&app) {
                if !WINDOW_ROLES.contains(&role(&window).as_str()) || window.has(State::Defunct) {
                    continue;
                }
                if ProcessIdentity::read(pid).as_ref() != Some(&identity) {
                    continue;
                }
                let current = self.targets.values().find(|prior| {
                    prior.pid == pid && prior.identity == identity && prior.window.same_as(&window)
                });
                let id = match current {
                    Some(target) => target.id.clone(),
                    None => random_id('t')?,
                };
                let target = Target {
                    id: id.clone(),
                    application_id: application_id.clone(),
                    pid,
                    identity: identity.clone(),
                    app: app.clone(),
                    window,
                };
                seen.entry(id).or_insert_with(|| {
                    records.push(window_record(&target, &displays));
                    target
                });
                if seen.len() == MAX_TARGETS {
                    break 'apps;
                }
            }
        }
        self.sessions
            .retain(|_, session| seen.contains_key(&session.target));
        self.targets = seen;
        Ok(
            json!({"protocol_version": 2, "targets": records, "mutations_enabled": policy_active,
            "focus_control": "probe_guarded_semantic", "visual_capture": false}),
        )
    }

    fn live_target(&mut self, id: &str) -> Result<Target> {
        let target = self
            .targets
            .get(id)
            .ok_or_else(|| Error::new("E_NO_TARGET", "unknown target"))?;
        let message = if ProcessIdentity::read(target.pid).as_ref() != Some(&target.identity) {
            "the application process ended or was replaced"
        } else if target.window.has(State::Defunct)
            || !WINDOW_ROLES.contains(&role(&target.window).as_str())
            || !children(&target.app)
                .iter()
                .any(|child| child.same_as(&target.window))
        {
            "the window was closed, hidden or replaced"
        } else {
            return Ok(target.clone());
        };
        self.targets.remove(id);
        self.sessions.retain(|_, session| session.target != id);
        Err(Error::new("E_TARGET_NOT_FOUND", message))
    }

    fn session(&mut self, target: &str, id: &str) -> Result<Target> {
        self.check_session(target, id)?;
        self.live_target(target).inspect_err(|_| {
            self.sessions.remove(id);
        })
    }

    fn check_session(&self, target: &str, id: &str) -> Result<()> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| Error::new("E_NO_SESSION", "unknown session"))?;
        if session.target != target {
            return Err(Error::new(
                "E_TARGET_MISMATCH",
                "session belongs to another target",
            ));
        }
        Ok(())
    }

    fn open(&mut self, target: &str, mode: &str) -> Result<Value> {
        if mode == "strict_isolated" {
            return Err(Error::new(
                "E_INTERFERENCE_RISK",
                "desktop strict isolation is unavailable",
            ));
        }
        if mode != "background_semantic" {
            return Err(Error::new(
                "E_UNSUPPORTED_ACTION",
                "physical input is unsupported on Linux",
            ));
        }
        self.atspi.pump();
        self.live_target(target)?;
        self.watch_events();
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(Error::new("E_RESOURCE_LIMIT", "too many sessions"));
        }
        let id = random_id('s')?;
        self.sessions.insert(
            id.clone(),
            Session {
                target: target.to_owned(),
                revision: 0,
                previous: Vec::new(),
                handles: HashMap::new(),
                ids: HashMap::new(),
                counter: 0,
                stale: false,
                focus: None,
            },
        );
        Ok(json!({"session_id": id}))
    }

    fn close(&mut self, target: &str, id: &str) -> Result<Value> {
        self.check_session(target, id)?;
        self.sessions.remove(id);
        Ok(json!({}))
    }

    fn snapshot(&mut self, target: &str, id: &str) -> Result<Value> {
        self.atspi.pump();
        let target = self.session(target, id)?;
        let session = &mut self.sessions.get_mut(id).expect("validated session");
        let mut elements = Vec::new();
        let mut handles = HashMap::new();
        let mut ids = HashMap::new();
        let mut used_bytes = 64;
        let mut byte_cap = false;
        // Where the application cannot be asked for its focused elements, note them
        // while every node is visited anyway; an action then only re-checks these.
        let focus_events = self
            .events
            .as_ref()
            .filter(|_| !target.window.has_interface(Interface::Collection))
            .map(|events| events.focus_events(&target.app));
        let mut focused = Vec::new();
        let mut focus_complete = focus_events.is_some();
        let mut visited = HashSet::new();
        let walked = walk(
            &target.window,
            Instant::now() + WALK_DEADLINE,
            |node, role, parent, grand| {
                let folded = role == "label" && matches!(parent, "push button" | "toggle button");
                let states = if folded && !focus_complete {
                    None
                } else {
                    node.states()
                };
                if focus_complete {
                    match &states {
                        Some(states)
                            if !states.has(State::Defunct)
                                && visited.insert(node.key())
                                && (!states.has(State::Focused) || focused.len() < MAX_FOCUSED) =>
                        {
                            if states.has(State::Focused) {
                                focused.push(node.clone());
                            }
                        }
                        _ => focus_complete = false,
                    }
                }
                let Some((mut record, handle)) = states.filter(|_| !folded).and_then(|states| {
                    classify(
                        node,
                        role,
                        parent,
                        grand,
                        &states,
                        &target.app,
                        &mut self.gtk4,
                    )
                }) else {
                    return Walk::Descend;
                };
                let identity = node.key();
                let element = session.ids.get(&identity).cloned().unwrap_or_else(|| {
                    session.counter += 1;
                    format!("e{}", session.counter)
                });
                record["id"] = json!(element);
                let size = serde_json::to_vec(&record).expect("JSON element").len() + 1;
                if used_bytes + size > MAX_REPLY || elements.len() >= MAX_ELEMENTS {
                    byte_cap = true;
                    return Walk::Stop;
                }
                used_bytes += size;
                ids.insert(identity, element.clone());
                elements.push(record);
                handles.insert(element, handle);
                Walk::Descend
            },
        );
        session.focus = focus_events
            .filter(|_| focus_complete && walked.complete && !walked.truncated && !byte_cap)
            .map(|events| FocusRecord {
                nodes: focused,
                events: Some(events),
            });
        if session.revision == 0 || session.stale || session.previous != elements {
            session.revision += 1;
            session.previous.clone_from(&elements);
        }
        session.stale = false;
        session.handles = handles;
        session.ids = ids;
        Ok(
            json!({"revision": session.revision, "truncated": walked.truncated || byte_cap, "elements": elements}),
        )
    }

    fn active_windows(&self) -> Result<Vec<(u32, String, String)>> {
        let desktop = self.atspi.desktop().ok_or_else(focus_incomplete)?;
        let deadline = Instant::now() + FOCUS_DEADLINE;
        let applications =
            verified_children(&desktop, MAX_ELEMENTS, deadline).ok_or_else(focus_incomplete)?;
        let mut active = Vec::new();
        for app in applications {
            for window in
                verified_children(&app, MAX_TARGETS, deadline).ok_or_else(focus_incomplete)?
            {
                if verified_state(&window, State::Active).ok_or_else(focus_incomplete)? {
                    let pid = app.process_id().ok_or_else(|| {
                        Error::new(
                            "E_INTERFERENCE_RISK",
                            "the process that owns an active window could not be verified",
                        )
                    })?;
                    active.push((pid, role(&window), name(&window)));
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(focus_incomplete());
        }
        active.sort_unstable();
        Ok(active)
    }

    fn focus_events(&self, target: &Target) -> Option<u64> {
        self.events
            .as_ref()
            .map(|events| events.focus_events(&target.app))
    }

    /// The focused nodes the last snapshot recorded, when they are still the complete
    /// answer: there is at least one, the application has reported no focus change
    /// since that walk began, and each of them still has the focused state.
    fn tracked_focus(&self, target: &Target, record: Option<&FocusRecord>) -> Option<FocusRecord> {
        let record = record.filter(|record| !record.nodes.is_empty())?;
        (record.events.is_some()
            && self.focus_events(target) == record.events
            && still_focused(&record.nodes).len() == record.nodes.len())
        .then(|| record.clone())
    }

    /// The active windows of the desktop and the focused elements of the target window
    /// before an action. The focused elements come from a query the application
    /// answers, else from the last snapshot's complete walk when it still holds, else
    /// from a visit of every node of the window.
    fn focus_before(
        &self,
        target: &Target,
        record: Option<&FocusRecord>,
    ) -> Result<(Focus, FocusProof)> {
        let active = self.active_windows()?;
        let events = self.focus_events(target);
        let (focused, proof) = if let Some(nodes) = self.atspi.focused_in(&target.window) {
            let focused = describe(&nodes);
            (focused, FocusProof::Query(FocusRecord { nodes, events }))
        } else if let Some(record) = self.tracked_focus(target, record) {
            (describe(&record.nodes), FocusProof::Tracked(record))
        } else {
            (walked_focus(&target.window)?, FocusProof::Walk)
        };
        Ok(((active, focused), proof))
    }

    /// The same two facts after the action. Nodes that had the focus are asked for
    /// their state again; the whole window is examined again, the way `proof` names,
    /// when nothing had the focus or the application reported a focus change.
    fn focus_after(&self, target: &Target, proof: &FocusProof) -> Result<Focus> {
        let active = self.active_windows()?;
        let again = |queried: bool| {
            queried
                .then(|| self.atspi.focused_in(&target.window))
                .flatten()
                .map_or_else(
                    || walked_focus(&target.window),
                    |nodes| Ok(describe(&nodes)),
                )
        };
        let focused = match proof {
            FocusProof::Walk => again(false)?,
            FocusProof::Query(record) if record.nodes.is_empty() => again(true)?,
            FocusProof::Query(record) | FocusProof::Tracked(record) => {
                let kept = still_focused(&record.nodes);
                let quiet = record.events.is_some() && self.focus_events(target) == record.events;
                if quiet || kept.len() != record.nodes.len() {
                    // Either nothing moved, or a node that had the focus lost it: the
                    // shorter list already differs from the one before the action.
                    describe(&kept)
                } else {
                    // The application reported a focus change, or its events are not
                    // observed, while the same nodes hold the focus: examine the whole
                    // window. When that cannot be completed the empty answer differs
                    // from the one before, so the caller reports that focus moved.
                    again(matches!(proof, FocusProof::Query(_))).unwrap_or_default()
                }
            }
        };
        Ok((active, focused))
    }

    fn watch_events(&mut self) {
        if self.events.is_none() {
            self.events = self.atspi.watch();
        }
    }

    fn wait_for_settle(&mut self, target: &Target) {
        self.watch_events();
        let start = Instant::now();
        let deadline = start + SETTLE_CAP;
        if let Some(events) = &self.events {
            events.begin(&target.app, start);
        }
        while Instant::now() < deadline {
            thread::sleep(SETTLE_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
            self.atspi.pump();
            let latest = self
                .events
                .as_ref()
                .and_then(EventWatch::last_event)
                .unwrap_or(start);
            if (latest > start && latest.elapsed() >= SETTLE_QUIET)
                || (latest == start && start.elapsed() >= SETTLE_GRACE)
            {
                break;
            }
        }
        if let Some(events) = &self.events {
            events.end();
        }
        self.atspi.pump();
    }

    fn act(&mut self, policy: &Policy, request: Act<'_>) -> Result<Value> {
        self.atspi.pump();
        let target = self.session(request.target, request.session)?;
        let session = &self.sessions[request.session];
        if session.stale || session.revision == 0 || request.revision != session.revision {
            return Err(Error::new(
                "E_STALE_REVISION",
                "observe again before acting",
            ));
        }
        let handle = session
            .handles
            .get(request.element)
            .ok_or_else(|| Error::new("E_NO_ELEMENT", "unknown element for this revision"))?
            .clone();
        let record = session.focus.clone();
        verify_live(&handle, &target, &mut self.gtk4)?;
        authorize(policy, &handle, &request, session)?;
        let authorized_option = match request.action {
            Action::Select(Some(value)) if SELECT_CONTAINERS.contains(&handle.role) => {
                let option = find_option(&handle.node, value)?;
                authorize_option(policy, &option.1)?;
                Some((value, option))
            }
            _ => None,
        };
        let (before, proof) = self.focus_before(&target, record.as_ref())?;
        let option = authorized_option
            .map(|(value, authorized)| {
                verify_live(&handle, &target, &mut self.gtk4)?;
                let live = find_option(&handle.node, value)?;
                if !authorized.0.same_as(&live.0) || authorized.1 != live.1 {
                    return Err(Error::new(
                        "E_STALE_ELEMENT",
                        "the selected option changed before dispatch",
                    ));
                }
                Ok(live)
            })
            .transpose()?;
        let result = match request.action {
            Action::Click => self.click(&handle),
            Action::Fill(value) => self.fill(&handle, value),
            Action::Check(wanted) => self.check(&handle, wanted),
            Action::Select(value) => self.select(&handle, value, option),
            Action::Scroll(direction) => self.scroll(&handle, direction),
        };
        let dispatched = match result {
            Ok(dispatched) => dispatched,
            Err(error) => {
                if error.may_have_executed {
                    self.sessions.remove(request.session);
                }
                return Err(error);
            }
        };
        if !dispatched {
            return Ok(json!({"applied": true}));
        }
        self.atspi.pump();
        self.wait_for_settle(&target);
        match self.focus_after(&target, &proof) {
            Ok(after) if after.0 == before.0 => {
                if after.1 != before.1 {
                    self.sessions
                        .get_mut(request.session)
                        .expect("validated session")
                        .stale = true;
                    return Ok(json!({"applied": true, "focus_moved": true}));
                }
            }
            _ => {
                self.sessions.remove(request.session);
                return Err(Error::after_dispatch("E_FOCUS_CHANGED", "another window or application became active during the action, so the session was closed; observe again"));
            }
        }
        Ok(json!({"applied": true}))
    }

    fn wait_until(&self, predicate: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + READBACK;
        loop {
            self.atspi.pump();
            if predicate() {
                return true;
            }
            if Instant::now() > deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(30));
        }
    }

    fn click(&self, handle: &Handle) -> Result<bool> {
        if !CLICK_ROLES.contains(&handle.role) {
            return Err(Error::new(
                "E_UNSUPPORTED_ACTION",
                "click is only supported on buttons, links, menu items, tabs, options and toggles",
            ));
        }
        match preferred_action(&handle.node, &["click", "press", "activate", "jump"]) {
            Some(index) => attempt(
                handle.node.do_action(index),
                "the click action failed",
                "the control refused the click action",
            ),
            None if handle.role == "tab" => self.select(handle, None, None),
            None => Err(Error::new(
                "E_PATTERN_UNSUPPORTED",
                "the control advertises no click action",
            )),
        }
    }

    fn fill(&self, handle: &Handle, value: &str) -> Result<bool> {
        let node = &handle.node;
        if handle.role != "textbox"
            || !handle.editable
            || handle.read_only
            || !node.has_interface(Interface::EditableText)
        {
            return Err(Error::new(
                "E_NOT_INTERACTABLE",
                "the control is not an editable text field",
            ));
        }
        attempt(
            node.set_text(value),
            "setting the text failed",
            "the control refused the new text",
        )?;
        if !self.wait_until(|| node.text(-1).as_deref() == Some(value)) {
            return Err(Error::after_dispatch(
                "E_INTERNAL",
                "text readback does not match the requested value",
            ));
        }
        Ok(true)
    }

    fn check(&self, handle: &Handle, desired: bool) -> Result<bool> {
        if !matches!(handle.role, "checkbox" | "radio" | "switch")
            && !matches!(
                handle.atspi_role.as_str(),
                "check menu item" | "radio menu item" | "toggle button"
            )
        {
            return Err(Error::new(
                "E_UNSUPPORTED_ACTION",
                "check is only supported on check boxes, radio buttons and toggles",
            ));
        }
        let node = &handle.node;
        let checked = || node.has(State::Checked) || node.has(State::Pressed);
        if checked() == desired {
            return Ok(false);
        }
        if handle.role == "radio" && !desired {
            return Err(Error::new(
                "E_UNSUPPORTED_ACTION",
                "a radio button cannot be unchecked directly",
            ));
        }
        let index =
            preferred_action(node, &["toggle", "click", "press", "activate"]).ok_or_else(|| {
                Error::new(
                    "E_PATTERN_UNSUPPORTED",
                    "the control advertises no toggle action",
                )
            })?;
        attempt(
            node.do_action(index),
            "the toggle action failed",
            "the control refused the toggle action",
        )?;
        if !self.wait_until(|| checked() == desired) {
            return Err(Error::after_dispatch(
                "E_INTERNAL",
                "checked state readback does not match",
            ));
        }
        Ok(true)
    }

    fn select(
        &self,
        handle: &Handle,
        value: Option<&str>,
        option: Option<(Node, String)>,
    ) -> Result<bool> {
        let (node, chosen_name) = if let Some((node, name)) = &option {
            (node, name.as_str())
        } else if SELECT_ROLES.contains(&handle.role) {
            if value.is_some_and(|value| {
                value.trim().to_lowercase() != handle.name.trim().to_lowercase()
            }) {
                return Err(Error::new(
                    "E_BAD_REQUEST",
                    "the value does not name this option",
                ));
            }
            (&handle.node, handle.name.as_str())
        } else {
            let message = if value.is_some() {
                "select with a value needs a combo box, list, list box, tab list or menu"
            } else {
                "select is only supported on options, list items, tabs and tree items"
            };
            return Err(Error::new("E_UNSUPPORTED_ACTION", message));
        };
        let (Some(parent), Some(index)) = (node.parent(), node.index_in_parent()) else {
            return Err(Error::new(
                "E_STALE_ELEMENT",
                "the option lost its container",
            ));
        };
        let menu_parent = if role(&parent) == "menu" {
            parent.parent()
        } else {
            None
        };
        let combo = menu_parent
            .as_ref()
            .filter(|grand| role(grand) == "combo box");
        let container = combo.unwrap_or(&parent);
        if !container.has_interface(Interface::Selection) {
            return Err(Error::new(
                "E_PATTERN_UNSUPPORTED",
                "the container offers no selection interface",
            ));
        }
        if option.is_some() {
            let authorized_parent = (combo.is_none() && parent.same_as(&handle.node))
                || menu_parent
                    .as_ref()
                    .is_some_and(|grand| grand.same_as(&handle.node));
            let current_at_index = parent
                .child_at(index)
                .is_some_and(|child| child.same_as(node));
            if !authorized_parent
                || !current_at_index
                || !OPTION_ATSPI_ROLES.contains(&role(node).as_str())
                || name(node) != chosen_name
            {
                return Err(Error::new(
                    "E_STALE_ELEMENT",
                    "the selected option changed before dispatch",
                ));
            }
        }
        if combo.is_none() && node.has(State::Selected) {
            return Ok(false);
        }
        attempt(
            container.select_child(index),
            "selection failed",
            "the container refused the selection",
        )?;
        if !self.wait_until(|| {
            if combo.is_some() {
                container
                    .selected()
                    .and_then(|selected| selected.index_in_parent())
                    == Some(index)
                    || name(container) == chosen_name
            } else {
                node.has(State::Selected)
            }
        }) {
            return Err(Error::after_dispatch(
                "E_INTERNAL",
                "selection readback does not match",
            ));
        }
        Ok(true)
    }

    fn scroll(&self, handle: &Handle, direction: Direction) -> Result<bool> {
        let bar = if handle.atspi_role == "scroll bar" {
            Some(handle.node.clone())
        } else {
            let bars: Vec<_> = children(&handle.node)
                .into_iter()
                .filter(|node| role(node) == "scroll bar")
                .collect();
            bars.iter()
                .find(|node| node.has(State::Vertical))
                .or_else(|| bars.first())
                .cloned()
        };
        let Some(bar) = bar.filter(|node| node.has_interface(Interface::Value)) else {
            return Err(Error::new(
                "E_PATTERN_UNSUPPORTED",
                "no scroll bar with a value interface",
            ));
        };
        let (Some(current), Some((low, high, increment))) = (
            bar.current_value().filter(|value| value.is_finite()),
            bar.value_range(),
        ) else {
            return Err(Error::new(
                "E_PATTERN_UNSUPPORTED",
                "the scroll bar value is unreadable",
            ));
        };
        let step = increment.max((high - low) / 10.0).max(1.0);
        let wanted = (if direction == Direction::Down {
            current + step
        } else {
            current - step
        })
        .clamp(low, high);
        if (wanted - current).abs() < 1e-6 {
            return Ok(false);
        }
        attempt(
            bar.set_value(wanted),
            "scrolling failed",
            "the scroll bar refused the new position",
        )?;
        if !self.wait_until(|| {
            bar.current_value()
                .is_some_and(|position| (position - current).abs() > 1e-6)
        }) {
            return Err(Error::after_dispatch(
                "E_INTERNAL",
                "scroll position readback did not change",
            ));
        }
        Ok(true)
    }
}

fn random_id(kind: char) -> Result<String> {
    let mut random = [0; 12];
    File::open("/dev/urandom")
        .and_then(|mut input| input.read_exact(&mut random))
        .map_err(|_| Error::new("E_INTERNAL", "could not allocate an opaque id"))?;
    let mut id = String::with_capacity(26);
    id.push(kind);
    id.push('_');
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in random {
        id.push(char::from(HEX[(byte >> 4) as usize]));
        id.push(char::from(HEX[(byte & 0xf) as usize]));
    }
    Ok(id)
}

fn bounded(text: String) -> String {
    text.chars()
        .filter(|ch| *ch != '\0')
        .take(MAX_TEXT)
        .collect()
}
fn role(node: &Node) -> String {
    node.role_name().unwrap_or_default().to_lowercase()
}
fn name(node: &Node) -> String {
    bounded(node.name().unwrap_or_default())
}
fn accessible_id(node: &Node) -> String {
    bounded(node.accessible_id().unwrap_or_default())
}
fn children(node: &Node) -> Vec<Node> {
    node.children(MAX_ELEMENTS as i32).collect()
}

fn window_record(target: &Target, displays: &Displays) -> Value {
    let bounds = target.window.bounds();
    json!({"target_id": target.id, "application_id": target.application_id, "label": name(&target.window),
        "window": {"bounds": {"coordinate_space": "desktop_physical_pixels",
            "x": bounds.map_or(0, |bounds| bounds.x), "y": bounds.map_or(0, |bounds| bounds.y),
            "width": bounds.map_or(0, |bounds| bounds.width.max(0)), "height": bounds.map_or(0, |bounds| bounds.height.max(0))},
            "display_ids": displays.ids_for(target.pid), "minimized": target.window.has(State::Iconified)}})
}

fn verified_children(node: &Node, maximum: usize, deadline: Instant) -> Option<Vec<Node>> {
    let count = node.child_count()?;
    if count as usize > maximum || Instant::now() >= deadline {
        return None;
    }
    let mut identities = BTreeSet::new();
    (0..count)
        .map(|index| {
            if Instant::now() >= deadline {
                return None;
            }
            let child = node.child_at(index)?;
            identities.insert(child.key()).then_some(child)
        })
        .collect()
}

fn verified_state(node: &Node, state: State) -> Option<bool> {
    let states = node.states()?;
    // libatspi represents an unavailable provider reply with a defunct set.
    (!states.has(State::Defunct)).then_some(states.has(state))
}

fn focus_incomplete() -> Error {
    Error::new(
        "E_INTERFERENCE_RISK",
        "the complete keyboard focus could not be verified",
    )
}

fn describe(nodes: &[Node]) -> Vec<(String, String, String)> {
    let mut focused: Vec<_> = nodes
        .iter()
        .map(|node| (role(node), name(node), accessible_id(node)))
        .collect();
    focused.sort_unstable();
    focused
}

fn still_focused(nodes: &[Node]) -> Vec<Node> {
    nodes
        .iter()
        .filter(|node| verified_state(node, State::Focused) == Some(true))
        .cloned()
        .collect()
}

fn walked_focus(window: &Node) -> Result<Vec<(String, String, String)>> {
    let mut focused =
        verified_focus(window, Instant::now() + FOCUS_DEADLINE).ok_or_else(focus_incomplete)?;
    focused.sort_unstable();
    Ok(focused)
}

fn verified_focus(root: &Node, deadline: Instant) -> Option<Vec<(String, String, String)>> {
    let mut pending = vec![root.clone()];
    let mut visited = HashMap::new();
    let mut focused = Vec::new();
    while let Some(node) = pending.pop() {
        // Keep a reference alive for each native identity until the proof completes.
        if Instant::now() >= deadline || visited.insert(node.key(), node.clone()).is_some() {
            return None;
        }
        if verified_state(&node, State::Focused)? {
            focused.push((role(&node), name(&node), accessible_id(&node)));
        }
        let available = MAX_ELEMENTS.checked_sub(visited.len() + pending.len())?;
        let children = verified_children(&node, available, deadline)?;
        pending.extend(children.into_iter().rev());
    }
    (Instant::now() < deadline).then_some(focused)
}

enum Walk {
    Descend,
    Stop,
}

struct Walked {
    /// The walk stopped at a bound before it had seen the whole tree.
    truncated: bool,
    /// Every container that was finished listed all of its children.
    complete: bool,
}

fn walk(
    root: &Node,
    deadline: Instant,
    mut visit: impl FnMut(&Node, &str, &str, &str) -> Walk,
) -> Walked {
    let mut stack = Vec::new();
    let (mut node, mut parent, mut grand) = (root.clone(), String::new(), String::new());
    let mut count = 0;
    let mut complete = true;
    let truncated = loop {
        if count >= MAX_ELEMENTS || Instant::now() > deadline {
            break true;
        }
        count += 1;
        let node_role = role(&node);
        match visit(&node, &node_role, &parent, &grand) {
            Walk::Descend => {
                // Fetch children lazily to preserve the budget on wide containers.
                stack.push((node.children(MAX_ELEMENTS as i32), node_role, parent));
            }
            Walk::Stop => break true,
        }
        let next = loop {
            let Some((children, parent_role, grand_role)) = stack.last_mut() else {
                break None;
            };
            if let Some(child) = children.next() {
                break Some((child, parent_role.clone(), grand_role.clone()));
            }
            complete &= children.complete();
            stack.pop();
        };
        match next {
            Some(next) => (node, parent, grand) = next,
            None => break false,
        }
    };
    Walked {
        truncated,
        complete,
    }
}

/// `app` is the application that owns the node whose states these are.
fn enabled(
    app: &Node,
    sensitive_state: bool,
    enabled_state: bool,
    gtk4: &mut HashMap<usize, (Node, bool)>,
) -> bool {
    if !sensitive_state || enabled_state {
        return sensitive_state;
    }
    gtk4.entry(app.key())
        .or_insert_with(|| {
            let gtk4 = app
                .toolkit_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("gtk"))
                && app
                    .toolkit_version()
                    .is_some_and(|version| version.starts_with('4'));
            (app.clone(), gtk4)
        })
        .1
}

fn classify(
    node: &Node,
    atspi_role: &str,
    parent: &str,
    grand: &str,
    states: &States,
    app: &Node,
    gtk4: &mut HashMap<usize, (Node, bool)>,
) -> Option<(Value, Handle)> {
    if states.has(State::Defunct) || !(states.has(State::Visible) || states.has(State::Showing)) {
        return None;
    }
    let checked = states.has(State::Checked) || states.has(State::Pressed);
    let editable = states.has(State::Editable);
    let read_only = states.has(State::ReadOnly);
    let selectable = states.has(State::Selectable);
    let role = match atspi_role {
        role if parent.is_empty() && WINDOW_ROLES.contains(&role) => "window",
        "list item" if selectable => "option",
        "menu item" if parent == "menu" && grand == "combo box" => "option",
        "toggle button" if checked => "checkbox",
        role => match public_role(role) {
            "textbox" if !editable && role != "password text" => "text",
            mapped => mapped,
        },
    };
    let accessible_id = accessible_id(node);
    let raw_name = name(node);
    let mut name = raw_name.clone();
    if name.is_empty() && PUBLIC_ROLES.contains(&role) {
        name = bounded(
            node.labels()
                .iter()
                .map(self::name)
                .filter(|label| !label.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if name.is_empty() && atspi_role == "scroll bar" {
        name = if states.has(State::Vertical) {
            "scroll bar (vertical)"
        } else {
            "scroll bar (horizontal)"
        }
        .to_owned();
    }
    if role == "generic" && name.is_empty() && accessible_id.is_empty() {
        return None;
    }
    let sensitive = atspi_role == "password text" || sensitive(&name) || sensitive(&accessible_id);
    let enabled = enabled(
        app,
        states.has(State::Sensitive),
        states.has(State::Enabled),
        gtk4,
    );
    let mut record = json!({"role": role, "name": name, "enabled": enabled});
    if !sensitive {
        let value = match role {
            "textbox" => node.text(MAX_TEXT as i32).map(bounded),
            "text" if !matches!(atspi_role, "label" | "static") => {
                node.text(MAX_TEXT as i32).map(bounded)
            }
            "combobox" => Some(
                node.selected()
                    .as_ref()
                    .map(self::name)
                    .filter(|label| !label.is_empty())
                    .unwrap_or_else(|| name.clone()),
            ),
            "slider" | "spinbutton" | "progressbar" => node.current_value().map(numeric_text),
            _ => None,
        };
        if let Some(value) = value {
            record["value"] = json!(value);
        }
    }
    if matches!(role, "checkbox" | "radio" | "switch")
        || matches!(
            atspi_role,
            "check menu item" | "radio menu item" | "toggle button"
        )
    {
        record["checked"] = json!(checked);
    }
    if matches!(
        role,
        "option" | "listitem" | "tab" | "treeitem" | "row" | "cell"
    ) || selectable
    {
        record["selected"] = json!(states.has(State::Selected));
    }
    if sensitive {
        record["sensitive"] = json!(true);
    }
    Some((
        record,
        Handle {
            node: node.clone(),
            role,
            atspi_role: atspi_role.to_owned(),
            name,
            raw_name,
            accessible_id,
            enabled,
            sensitive,
            editable,
            read_only,
        },
    ))
}

fn numeric_text(value: f64) -> String {
    // Preserve the six significant digits in the helper's %g formatting.
    let mut buffer = [0; 64];
    let size = unsafe {
        libc::snprintf(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            c"%g".as_ptr(),
            value,
        )
    };
    if size < 0 || size as usize >= buffer.len() {
        return String::new();
    }
    String::from_utf8_lossy(&buffer[..size as usize]).into_owned()
}

fn public_role(role: &str) -> &'static str {
    match role {
        "push button" | "button" | "toggle button" => "button",
        "switch" => "switch",
        "text" | "entry" | "password text" | "editbar" | "document text" | "terminal" => "textbox",
        "check box" => "checkbox",
        "check menu item" | "radio menu item" | "menu item" => "menuitem",
        "radio button" => "radio",
        "combo box" => "combobox",
        "list item" => "listitem",
        "link" => "link",
        "page tab" => "tab",
        "page tab list" => "tablist",
        "menu" | "menu bar" => "menu",
        "slider" | "scroll bar" => "slider",
        "spin button" => "spinbutton",
        "scroll pane" | "section" | "form" => "region",
        "progress bar" => "progressbar",
        "status bar" | "tooltip" => "status",
        "label" | "static" => "text",
        "heading" => "heading",
        "paragraph" => "paragraph",
        "image" | "icon" => "img",
        "tool bar" => "toolbar",
        "table" => "table",
        "table row" => "row",
        "table cell" => "cell",
        "table column header" => "columnheader",
        "table row header" => "rowheader",
        "tree" | "tree table" => "tree",
        "tree item" => "treeitem",
        "list" => "list",
        "list box" => "listbox",
        "dialog" => "dialog",
        "alert" | "notification" => "alert",
        "frame" | "window" => "window",
        "article" => "article",
        "caption" => "caption",
        "block quote" => "blockquote",
        "code" => "code",
        "figure" => "figure",
        "grid" => "grid",
        "grid cell" => "gridcell",
        _ => "generic",
    }
}

fn verify_live(
    handle: &Handle,
    target: &Target,
    gtk4: &mut HashMap<usize, (Node, bool)>,
) -> Result<()> {
    let node = &handle.node;
    let states = node
        .states()
        .filter(|states| !states.has(State::Defunct))
        .ok_or_else(|| Error::new("E_STALE_ELEMENT", "element is gone"))?;
    if role(node) != handle.atspi_role
        || accessible_id(node) != handle.accessible_id
        || name(node) != handle.raw_name
    {
        return Err(Error::new(
            "E_STALE_ELEMENT",
            "element changed since the last snapshot",
        ));
    }
    if !enabled(
        &target.app,
        states.has(State::Sensitive),
        states.has(State::Enabled),
        gtk4,
    ) {
        return Err(Error::new("E_POLICY_DENIED", "the control is disabled now"));
    }
    let mut parent = Some(node.clone());
    for _ in 0..64 {
        let Some(current) = parent else { break };
        if current.same_as(&target.window) {
            return Ok(());
        }
        parent = current.parent();
    }
    Err(Error::new(
        "E_STALE_ELEMENT",
        "element left the target window",
    ))
}

fn authorize(policy: &Policy, handle: &Handle, request: &Act<'_>, session: &Session) -> Result<()> {
    if !handle.enabled {
        return Err(Error::new("E_POLICY_DENIED", "disabled control"));
    }
    if handle.sensitive {
        return Err(Error::new("E_PRIVACY_BLOCKED", "sensitive control"));
    }
    if request.approved && policy.mode != Some(Mode::Ask) {
        return Err(Error::new(
            "E_BAD_REQUEST",
            "approved is only accepted with --operation-mode ask",
        ));
    }
    if policy.allow_all {
        return Ok(());
    }
    if let Some(controls) = &policy.controls {
        let action = request.action.name();
        let allowed = controls.get(&handle.accessible_id).is_some_and(|control| {
            (control.role == handle.role || control.role == handle.atspi_role)
                && control.allowed.iter().any(|allowed| allowed == action)
        });
        if !allowed {
            return Err(Error::new(
                "E_POLICY_DENIED",
                "control, role or action is not in the trusted allowlist",
            ));
        }
        if session
            .handles
            .values()
            .filter(|other| other.accessible_id == handle.accessible_id)
            .take(2)
            .count()
            != 1
        {
            return Err(Error::new(
                "E_POLICY_DENIED",
                "the accessible id is not unique within the window",
            ));
        }
        return Ok(());
    }
    let Some(mode) = policy.mode else {
        return Err(Error::new("E_POLICY_DENIED", "mutations are disabled without --allow-all, --controls-file or --operation-mode standard"));
    };
    if !matches!(request.action, Action::Scroll(_))
        && !request.approved
        && (consequential(&handle.name) || consequential(&handle.accessible_id))
    {
        let message = match mode {
            Mode::Standard => "consequential control; the standard tier refuses it",
            Mode::Ask => "consequential control; retry with the one-shot host approval",
        };
        return Err(Error::new("E_APPROVAL_REQUIRED", message));
    }
    Ok(())
}

fn authorize_option(policy: &Policy, name: &str) -> Result<()> {
    if policy.allow_all
        || policy.controls.is_some()
        || policy.mode.is_none()
        || !consequential(name)
    {
        return Ok(());
    }
    let suffix = if policy.mode == Some(Mode::Ask) {
        " with the one-shot host approval"
    } else {
        " (the standard tier refuses it)"
    };
    Err(Error::new("E_APPROVAL_REQUIRED", format!("the option this value names is consequential; select the option element itself{suffix}")))
}

fn find_option(node: &Node, value: &str) -> Result<(Node, String)> {
    let options: Vec<_> = children(node)
        .into_iter()
        .flat_map(|child| {
            if role(&child) == "menu" {
                children(&child)
            } else {
                vec![child]
            }
        })
        .filter(|child| OPTION_ATSPI_ROLES.contains(&role(child).as_str()))
        .map(|child| {
            let name = name(&child);
            (child, name)
        })
        .collect();
    let wanted = value.trim();
    let exact: Vec<_> = options
        .iter()
        .filter(|(_, name)| name == wanted)
        .take(2)
        .collect();
    let matched = if exact.is_empty() {
        let wanted = wanted.to_lowercase();
        options
            .iter()
            .filter(|(_, name)| name.trim().to_lowercase() == wanted)
            .take(2)
            .collect()
    } else {
        exact
    };
    if let [chosen] = matched.as_slice() {
        return Ok((chosen.0.clone(), chosen.1.clone()));
    }
    let offered: BTreeSet<_> = options
        .iter()
        .map(|(_, name)| name.as_str())
        .filter(|name| !name.is_empty())
        .collect();
    let offered = if offered.is_empty() {
        "none".to_owned()
    } else {
        offered.into_iter().collect::<Vec<_>>().join(", ")
    };
    Err(Error::new(
        "E_NO_ELEMENT",
        format!("no single option {value:?} in this container; it offers: {offered}"),
    ))
}

fn preferred_action(node: &Node, preferred: &[&str]) -> Option<i32> {
    let actions = node.actions();
    preferred
        .iter()
        .find_map(|wanted| actions.iter().position(|action| action == wanted))
        .map(|index| index as i32)
}

fn attempt(result: Option<bool>, failure: &'static str, refusal: &'static str) -> Result<bool> {
    match result {
        Some(true) => Ok(true),
        Some(false) => Err(Error::new("E_NOT_INTERACTABLE", refusal)),
        None => Err(Error::after_dispatch("E_INTERNAL", failure)),
    }
}
