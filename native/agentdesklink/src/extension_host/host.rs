//! Shared shape of the sidecar: the VS Code surface (`trait VsCode`), the host
//! snapshot, the single shared state (`Shared<Host>`), the lanes and the
//! cancellation token. Every other module in `extension_host` builds on these
//! types and none of them needs to change this file to add its own state:
//! each module owns a `State` struct in its own file, and `Host` only holds
//! one field per module.
//!
//! Locking rule (design 3.4): nothing may wait for the shim while it holds the
//! state lock, and the reader thread may never wait for the shim at all (it is
//! the thread that would receive the answer). `Shared::with` and the reader
//! mark the current thread, and every blocking `VsCode` call checks the mark
//! through [`ensure_may_block`]: a violation panics in debug and test builds
//! and returns an `internal` error in release builds, so it cannot deadlock
//! silently. Notifications (`log`, `mcp_changed`, `panel_post`) only enqueue
//! and are allowed anywhere.

use super::{
    approval, browser, clients, control, log::Logger, panel, policy, provider, runtime, settings,
    updates, wire::RpcError,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    cell::Cell,
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        mpsc::{Sender, channel},
    },
    thread,
    time::{Duration, Instant},
};

// ---------------------------------------------------------------------------
// Blocking guard
// ---------------------------------------------------------------------------

thread_local! {
    static STATE_DEPTH: Cell<u32> = const { Cell::new(0) };
    static READER_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Marks the current thread as the one that reads the shim's messages.
pub fn mark_reader_thread(reader: bool) {
    READER_THREAD.with(|flag| flag.set(reader));
}

/// True while the current thread is inside `Shared::with`.
pub fn state_locked() -> bool {
    STATE_DEPTH.with(Cell::get) > 0
}

/// Must be called by every operation that waits for the shim (the production
/// `Peer` and `FakeVsCode` both do). `what` names the operation for the
/// diagnostic.
pub fn ensure_may_block(what: &str) -> Result<(), RpcError> {
    let reason = if state_locked() {
        "while holding the extension host state lock"
    } else if READER_THREAD.with(Cell::get) {
        "on the extension host reader thread"
    } else {
        return Ok(());
    };
    if cfg!(debug_assertions) {
        panic!("{what} waits for VS Code {reason}");
    }
    eprintln!("agentdesklink: {what} waits for VS Code {reason}");
    Err(RpcError::internal())
}

struct DepthGuard;

impl DepthGuard {
    fn enter() -> Self {
        STATE_DEPTH.with(|depth| {
            assert!(
                depth.get() == 0,
                "nested access to the extension host state would deadlock"
            );
            depth.set(1);
        });
        Self
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        STATE_DEPTH.with(|depth| depth.set(0));
    }
}

/// The one mutex of the sidecar. The value is only reachable inside a closure,
/// so a guard can never be kept across a call to the shim by accident, and the
/// closure runs with the blocking guard armed.
pub struct Shared<T> {
    value: Mutex<T>,
}

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Self {
            value: Mutex::new(value),
        }
    }

    /// Runs `action` with exclusive access. Keep it short: no file or network
    /// I/O that can stall, and no blocking `VsCode` call (checked).
    pub fn with<R>(&self, action: impl FnOnce(&mut T) -> R) -> R {
        let _depth = DepthGuard::enter();
        let mut value = self.value.lock().unwrap_or_else(PoisonError::into_inner);
        action(&mut value)
    }
}

// ---------------------------------------------------------------------------
// Cancellation
// ---------------------------------------------------------------------------

type Listener = Box<dyn FnOnce() + Send>;

struct CancelState {
    cancelled: bool,
    next: u64,
    listeners: Vec<(u64, Listener)>,
}

struct CancelInner {
    state: Mutex<CancelState>,
    changed: Condvar,
}

/// A one-way cancellation flag. The router creates one per request from the
/// shim and triggers it on `$/cancel`; modules create their own to withdraw a
/// modal or to stop a timer (`Context::stopping`).
#[derive(Clone)]
pub struct Cancel(Arc<CancelInner>);

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self(Arc::new(CancelInner {
            state: Mutex::new(CancelState {
                cancelled: false,
                next: 0,
                listeners: Vec::new(),
            }),
            changed: Condvar::new(),
        }))
    }

    pub fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CancelState> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Cancels. Returns true for the call that changed the state. Listeners
    /// run on the calling thread, outside the token's lock.
    pub fn cancel(&self) -> bool {
        let listeners = {
            let mut state = self.lock();
            if state.cancelled {
                return false;
            }
            state.cancelled = true;
            std::mem::take(&mut state.listeners)
        };
        self.0.changed.notify_all();
        for (_, listener) in listeners {
            listener();
        }
        true
    }

    /// Sleeps for `duration` or until cancelled. Returns true when cancelled.
    /// This is the timer primitive of the sidecar: `stopping.wait(period)`.
    pub fn wait(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        let mut state = self.lock();
        while !state.cancelled {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            state = self
                .0
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    /// Calls `listener` once when the token is cancelled (immediately if it
    /// already is). Dropping the subscription removes a listener that has not
    /// run yet.
    pub fn subscribe(&self, listener: impl FnOnce() + Send + 'static) -> Subscription {
        let mut state = self.lock();
        if state.cancelled {
            drop(state);
            listener();
            return Subscription(None);
        }
        let id = state.next;
        state.next += 1;
        state.listeners.push((id, Box::new(listener)));
        Subscription(Some((self.clone(), id)))
    }
}

pub struct Subscription(Option<(Cancel, u64)>);

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some((cancel, id)) = self.0.take() {
            cancel.lock().listeners.retain(|(other, _)| *other != id);
        }
    }
}

// ---------------------------------------------------------------------------
// Lanes
// ---------------------------------------------------------------------------

/// An ordered worker: jobs of one lane run one at a time in submission order
/// on that lane's own thread; different lanes run concurrently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// `mcp.provide`.
    Provider,
    /// `panel.open`, `panel.message`, `panel.closed` in receive order. Hand
    /// saves and modals to `PanelSave` so the panel keeps answering.
    Panel,
    /// Panel save flows (the old `saves` queue), including their modals.
    PanelSave,
    /// Approval modals, one at a time (the old `decisionQueue`).
    ApprovalModal,
    /// External AI client detection, registration and synchronisation.
    Clients,
    /// Update checks, downloads and installs.
    Updates,
    /// Emergency stop and resume. Nothing else runs here, so a stop never
    /// waits behind a modal.
    Control,
    /// Remaining commands.
    Misc,
}

const LANES: [(Lane, &str); 8] = [
    (Lane::Provider, "provider"),
    (Lane::Panel, "panel"),
    (Lane::PanelSave, "panel-save"),
    (Lane::ApprovalModal, "approval-modal"),
    (Lane::Clients, "clients"),
    (Lane::Updates, "updates"),
    (Lane::Control, "control"),
    (Lane::Misc, "misc"),
];

type Job = Box<dyn FnOnce() + Send>;

pub struct Lanes {
    senders: [Mutex<Option<Sender<Job>>>; 8],
}

impl Default for Lanes {
    fn default() -> Self {
        Self::new()
    }
}

impl Lanes {
    pub fn new() -> Self {
        Self {
            senders: std::array::from_fn(|_| Mutex::new(None)),
        }
    }

    /// Queues `job`. A panic inside a job is contained: the lane continues
    /// with the next job.
    pub fn spawn(&self, lane: Lane, job: impl FnOnce() + Send + 'static) {
        let index = LANES
            .iter()
            .position(|(candidate, _)| *candidate == lane)
            .unwrap_or(LANES.len() - 1);
        let mut sender = self.senders[index]
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let sender = sender.get_or_insert_with(|| {
            let (sender, receiver) = channel::<Job>();
            let name = format!("adl-lane-{}", LANES[index].1);
            thread::Builder::new()
                .name(name)
                .spawn(move || {
                    for job in receiver {
                        if catch_unwind(AssertUnwindSafe(job)).is_err() {
                            eprintln!("agentdesklink: an extension host job panicked");
                        }
                    }
                })
                .expect("cannot start an extension host lane");
            sender
        });
        // The receiver lives as long as the lane thread, which only ends when
        // this sender is dropped.
        let _ = sender.send(Box::new(job));
    }

    /// Waits until every job queued on `lane` before this call has finished.
    #[cfg(test)]
    pub fn flush(&self, lane: Lane) {
        let (done, wait) = channel();
        self.spawn(lane, move || {
            let _ = done.send(());
        });
        let _ = wait.recv();
    }
}

// ---------------------------------------------------------------------------
// Host snapshot (shim -> sidecar)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub uri: String,
    pub fs_path: String,
}

/// One `agentdesklink.*` setting: `config.get(key)` and the three scoped
/// values of `inspect`. An unset scope is `None` (absent or `null` on the wire).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct ConfigValue {
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub global: Option<Value>,
    #[serde(default)]
    pub workspace: Option<Value>,
    #[serde(default)]
    pub folder: Option<Value>,
}

/// The shim's view of VS Code at one `seq`. Keys of `config` are the
/// manifest's property names without the `agentdesklink.` prefix.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct Snapshot {
    pub seq: u64,
    pub trusted: bool,
    pub folders: Vec<Folder>,
    pub config: BTreeMap<String, ConfigValue>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Cause {
    Config,
    Folders,
    Trust,
}

/// `host.changed`. The new snapshot is already stored in `Host::snapshot`
/// when the modules' `host_changed` hooks see this.
#[derive(Clone, Debug, PartialEq)]
pub struct HostChange {
    pub seq: u64,
    pub cause: Cause,
    /// Changed setting keys (without prefix); empty unless `cause` is config.
    pub keys: Vec<String>,
    /// The snapshot that was current before this change.
    pub previous: Snapshot,
}

/// Parameters of `initialize`, fixed for the life of the process.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Init {
    pub extension_version: String,
    pub extension_path: String,
    pub global_storage_path: String,
    /// `process.execPath` of the extension host, for the host-target conflict
    /// check (`launch::conflict`).
    pub exec_path: String,
    pub platform: String,
    /// `process.arch` of the extension host. It is part of the contract (an
    /// `initialize` without it is refused), but nothing is decided by it:
    /// the sidecar knows its own target from its build.
    #[allow(dead_code)]
    pub arch: String,
    pub language: String,
    pub machine_id: String,
    #[serde(default)]
    pub remote_name: Option<String>,
    /// Ids of the installed extensions.
    pub extensions: Vec<String>,
    pub global_state: Map<String, Value>,
    pub workspace_state: Map<String, Value>,
    pub snapshot: Snapshot,
    /// True when the shim started this process to replace one that ended
    /// abnormally. A sidecar always creates a fresh operation-control epoch
    /// and approval token on start; after a restart it must also treat every
    /// earlier epoch and token as revoked (design 2.2).
    pub restart: bool,
}

/// Why approvals and published credentials are withdrawn. Passed to
/// `approval::revoke`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revocation {
    Config,
    Folders,
    Trust,
    EmergencyStop,
    HostConflict,
    Restart,
    Shutdown,
}

// ---------------------------------------------------------------------------
// VS Code surface (sidecar -> shim)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigTarget {
    Global,
    Workspace,
}

impl ConfigTarget {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateScope {
    Global,
    Workspace,
}

impl StateScope {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

impl Level {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiItem {
    /// Returned by `ui_message` when the user picks this button.
    pub id: String,
    pub title: String,
    /// `isCloseAffordance`: the button Escape and the close box stand for.
    pub close: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiMessage {
    pub level: Level,
    pub text: String,
    pub modal: bool,
    pub detail: Option<String>,
    pub items: Vec<UiItem>,
}

impl UiMessage {
    pub fn new(level: Level, text: impl Into<String>) -> Self {
        Self {
            level,
            text: text.into(),
            modal: false,
            detail: None,
            items: Vec::new(),
        }
    }
}

/// `showOpenDialog` for exactly one entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenDialog {
    pub title: String,
    pub open_label: String,
    pub default_path: Option<String>,
    pub files: bool,
    pub folders: bool,
    /// Filter label to extensions without the dot.
    pub filters: BTreeMap<String, Vec<String>>,
}

/// The five named host actions. There is no way to run an arbitrary command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostAction {
    /// Opens the Settings editor filtered to `agentdesklink`.
    OpenSettings,
    /// Reveals the AgentDeskLink view.
    FocusPanel,
    /// Installs a staged VSIX from an absolute path.
    InstallVsix {
        path: String,
    },
    ReloadWindow,
    /// Shows the output channel without taking focus.
    ShowLog,
}

/// Everything the sidecar can ask VS Code to do (design 3.3, sidecar to shim).
/// Production is `peer::Peer`; unit tests use `testing::FakeVsCode`.
///
/// The five methods that return a `Result` wait for the shim and therefore
/// must not be called inside `Shared::with` or from a `host_changed`, `start`
/// or `shutdown` hook (checked by [`ensure_may_block`]). The three
/// notifications never wait.
pub trait VsCode: Send + Sync {
    /// `getConfiguration('agentdesklink').update(key, value, target)`.
    /// `Value::Null` removes the value at that scope. The shim refuses keys
    /// that are not in the manifest (`rejected`).
    fn config_update(&self, key: &str, value: &Value, target: ConfigTarget)
    -> Result<(), RpcError>;

    /// `globalState` / `workspaceState` `.update(key, value)`. `key` must
    /// start with `agentdesklink.`; `Value::Null` deletes it. Prefer
    /// `Context::update_state`, which also updates `Host`'s mirror.
    fn state_update(&self, scope: StateScope, key: &str, value: &Value) -> Result<(), RpcError>;

    /// Shows a message and waits without a deadline for the choice: the `id`
    /// of the picked item or `None` when dismissed. Cancelling `cancel`
    /// withdraws the request and returns `cancelled`; a later answer is
    /// ignored.
    fn ui_message(&self, message: &UiMessage, cancel: &Cancel) -> Result<Option<String>, RpcError>;

    /// Lets the user pick one file or folder; the path or `None`.
    fn ui_open_dialog(
        &self,
        dialog: &OpenDialog,
        cancel: &Cancel,
    ) -> Result<Option<String>, RpcError>;

    fn host_run(&self, action: &HostAction) -> Result<(), RpcError>;

    /// One line for the output channel. Text beyond 8 KiB is cut. Never pass
    /// tokens, environment values or page content.
    fn log(&self, level: Level, text: &str);

    /// Fires the MCP definition change event; VS Code then calls
    /// `mcp.provide` again.
    fn mcp_changed(&self);

    /// `webview.postMessage`. Only the newest unsent post is kept, so every
    /// post must be complete on its own (a full render, not a delta).
    fn panel_post(&self, message: &Value);
}

// ---------------------------------------------------------------------------
// Shared state and context
// ---------------------------------------------------------------------------

/// All mutable state of the sidecar, behind `Context::state`.
///
/// The first three fields are maintained by the router (`mod.rs`); each of the
/// others belongs to the module of the same name, which defines its `State`
/// (with `Default`) in its own file.
#[derive(Default)]
pub struct Host {
    /// Latest snapshot from `initialize` or `host.changed`.
    pub snapshot: Snapshot,
    /// Mirror of `globalState`, updated by `Context::update_state`.
    pub global_state: Map<String, Value>,
    /// Mirror of `workspaceState`.
    pub workspace_state: Map<String, Value>,
    pub settings: settings::State,
    pub runtime: runtime::State,
    pub control: control::State,
    pub browser: browser::State,
    pub provider: provider::State,
    pub policy: policy::State,
    pub approval: approval::State,
    pub panel: panel::State,
    pub clients: clients::State,
    pub updates: updates::State,
}

/// What every handler and hook receives. Cheap to share (`Arc<Context>`).
pub struct Context {
    pub init: Init,
    pub vscode: Arc<dyn VsCode>,
    pub state: Shared<Host>,
    pub lanes: Lanes,
    pub log: Logger,
    /// Cancelled when the sidecar begins to shut down (`shutdown` request or
    /// end of input). Background threads use `stopping.wait(period)` as their
    /// timer and end when it returns true.
    pub stopping: Cancel,
}

impl Context {
    pub fn new(init: Init, vscode: Arc<dyn VsCode>) -> Arc<Self> {
        let host = Host {
            snapshot: init.snapshot.clone(),
            global_state: init.global_state.clone(),
            workspace_state: init.workspace_state.clone(),
            ..Host::default()
        };
        Arc::new(Self {
            log: Logger::new(Arc::clone(&vscode)),
            init,
            vscode,
            state: Shared::new(host),
            lanes: Lanes::new(),
            stopping: Cancel::new(),
        })
    }

    /// `seq` of the snapshot the sidecar currently holds.
    pub fn seq(&self) -> u64 {
        self.state.with(|host| host.snapshot.seq)
    }

    /// Stores a memento value through the shim and, on success, in the mirror.
    pub fn update_state(&self, scope: StateScope, key: &str, value: Value) -> Result<(), RpcError> {
        self.vscode.state_update(scope, key, &value)?;
        self.state.with(|host| {
            let mirror = match scope {
                StateScope::Global => &mut host.global_state,
                StateScope::Workspace => &mut host.workspace_state,
            };
            if value.is_null() {
                mirror.remove(key);
            } else {
                mirror.insert(key.to_owned(), value);
            }
        });
        Ok(())
    }

    /// Shows a non-modal message without waiting for it to be dismissed.
    /// Allowed anywhere, including hooks and inside the state lock.
    pub fn toast(self: &Arc<Self>, level: Level, text: impl Into<String>) {
        let context = Arc::clone(self);
        let message = UiMessage::new(level, text);
        let _ = thread::Builder::new()
            .name("adl-toast".into())
            .spawn(move || {
                let _ = context.vscode.ui_message(&message, &context.stopping);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn blocking_is_refused_inside_the_state_lock_and_on_the_reader_thread() {
        let shared = Shared::new(0_u8);
        assert!(ensure_may_block("test").is_ok());
        let inside = catch_unwind(AssertUnwindSafe(|| {
            shared.with(|_| ensure_may_block("test").is_err())
        }));
        // Debug builds panic, release builds report an error; neither waits.
        assert!(inside.unwrap_or(true));
        assert!(
            !state_locked(),
            "the mark is cleared when the closure unwinds"
        );
        assert!(ensure_may_block("test").is_ok());

        let reader = thread::spawn(|| {
            mark_reader_thread(true);
            catch_unwind(|| ensure_may_block("test").is_err()).unwrap_or(true)
        });
        assert!(reader.join().unwrap());
    }

    #[test]
    fn nested_state_access_is_detected_instead_of_deadlocking() {
        let shared = Shared::new(1_u8);
        let nested = catch_unwind(AssertUnwindSafe(|| {
            shared.with(|_| shared.with(|value| *value))
        }));
        assert!(nested.is_err());
        assert_eq!(
            shared.with(|value| *value),
            1,
            "the lock is usable afterwards"
        );
    }

    #[test]
    fn a_lane_keeps_order_and_survives_a_panicking_job() {
        let lanes = Lanes::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        for index in 0..20 {
            let seen = Arc::clone(&seen);
            lanes.spawn(Lane::Misc, move || {
                if index == 5 {
                    panic!("job failure");
                }
                seen.lock().unwrap().push(index);
            });
        }
        lanes.flush(Lane::Misc);
        let expected: Vec<_> = (0..20).filter(|index| *index != 5).collect();
        assert_eq!(*seen.lock().unwrap(), expected);
    }

    #[test]
    fn lanes_run_independently() {
        let lanes = Arc::new(Lanes::new());
        let (release, blocked) = channel::<()>();
        lanes.spawn(Lane::ApprovalModal, move || {
            let _ = blocked.recv();
        });
        // A stuck modal lane does not delay the control lane.
        lanes.flush(Lane::Control);
        release.send(()).unwrap();
        lanes.flush(Lane::ApprovalModal);
    }

    #[test]
    fn cancel_runs_listeners_once_and_wakes_waiters() {
        let cancel = Cancel::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let first = {
            let calls = Arc::clone(&calls);
            cancel.subscribe(move || {
                calls.fetch_add(1, Ordering::SeqCst);
            })
        };
        let dropped = {
            let calls = Arc::clone(&calls);
            cancel.subscribe(move || {
                calls.fetch_add(10, Ordering::SeqCst);
            })
        };
        drop(dropped);
        assert!(!cancel.wait(Duration::from_millis(10)));
        let waiter = {
            let cancel = cancel.clone();
            thread::spawn(move || cancel.wait(Duration::from_secs(30)))
        };
        thread::sleep(Duration::from_millis(30));
        assert!(cancel.cancel());
        assert!(!cancel.cancel());
        assert!(waiter.join().unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(first);
        // A listener added after the fact runs at once.
        let late = {
            let calls = Arc::clone(&calls);
            cancel.subscribe(move || {
                calls.fetch_add(100, Ordering::SeqCst);
            })
        };
        drop(late);
        assert_eq!(calls.load(Ordering::SeqCst), 101);
        assert!(cancel.wait(Duration::from_secs(30)));
    }
}
