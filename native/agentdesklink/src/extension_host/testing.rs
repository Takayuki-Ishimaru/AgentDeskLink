//! Test support that lives inside the crate.
//!
//! * [`probe`] implements the `$/probe` request. It exists so that the wire
//!   tests can make the real binary sleep, call the shim and flood its send
//!   queue before any feature module exists. It is refused unless the process
//!   was started with `ADL_EXTENSION_HOST_PROBE=1`, the shim never sends it,
//!   and nothing it does reaches beyond the connection it arrived on.
//! * `FakeVsCode` (test builds only) is the in-process `VsCode` for unit
//!   tests of the feature modules: scoped configuration, trust, folders,
//!   mementos, scripted answers to modals and dialogs, injected failures and
//!   a record of every call in order.

use super::{
    host::{Cancel, Context},
    peer::Peer,
    wire::RpcError,
};
use serde_json::{Value, json};
use std::{sync::Arc, thread, time::Duration};

pub const PROBE_ENV: &str = "ADL_EXTENSION_HOST_PROBE";
pub const PROBE_METHOD: &str = "$/probe";

fn outcome(result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(value) => json!({"result": value}),
        Err(error) => json!({"error": error.to_json()}),
    }
}

/// Runs one probe operation on its own thread. See
/// `docs/EXTENSION_HOST_PROTOCOL.md`, section "Test probe".
pub fn probe(
    context: &Arc<Context>,
    peer: &Peer,
    params: &Value,
    cancel: &Cancel,
) -> Result<Value, RpcError> {
    let count = params["count"].as_u64().unwrap_or(1);
    let method = params["method"].as_str().unwrap_or_default();
    let inner = &params["params"];
    let deadline = params["timeoutMs"].as_u64().map(Duration::from_millis);
    match params["op"].as_str() {
        // Sleeps until the time is over or the request is cancelled.
        Some("sleep") => {
            if cancel.wait(Duration::from_millis(params["ms"].as_u64().unwrap_or(0))) {
                Err(RpcError::cancelled())
            } else {
                Ok(json!({"slept": true}))
            }
        }
        // One request to the shim; its outcome is the probe's result.
        Some("call") => Ok(outcome(peer.request(
            method,
            inner.clone(),
            deadline,
            cancel,
        ))),
        // `count` concurrent requests to the shim.
        Some("calls") => {
            let calls: Vec<_> = (0..count)
                .map(|_| {
                    let peer = peer.clone();
                    let cancel = cancel.clone();
                    let (method, inner) = (method.to_owned(), inner.clone());
                    thread::spawn(move || peer.request(&method, inner, deadline, &cancel))
                })
                .collect();
            let results: Vec<_> = calls
                .into_iter()
                .map(|call| outcome(call.join().unwrap_or_else(|_| Err(RpcError::internal()))))
                .collect();
            Ok(json!({"results": results}))
        }
        // `count` notifications; `index` is added to object parameters.
        Some("notify") => {
            for index in 0..count {
                let mut inner = inner.clone();
                if let Value::Object(members) = &mut inner {
                    members.insert("index".into(), index.into());
                }
                match method {
                    "log" => context.log.info(format!(
                        "{} {index}",
                        inner["text"].as_str().unwrap_or_default()
                    )),
                    "mcp.changed" => context.vscode.mcp_changed(),
                    "panel.post" => context.vscode.panel_post(&inner),
                    other => peer.notify(other, &inner),
                }
            }
            Ok(json!({"sent": count}))
        }
        // A request to the shim from inside the state lock: must be refused
        // (release) or panic (debug), never wait.
        Some("lockedCall") => context.state.with(|_| {
            peer.request(method, inner.clone(), deadline, cancel)
                .map(|_| json!({"waited": true}))
        }),
        // What the sidecar currently believes about the host.
        Some("state") => Ok(context.state.with(|host| {
            json!({
                "seq": host.snapshot.seq,
                "trusted": host.snapshot.trusted,
                "folders": host.snapshot.folders.len(),
                "configKeys": host.snapshot.config.keys().collect::<Vec<_>>(),
                "restart": context.init.restart,
                "stopping": context.stopping.is_cancelled(),
            })
        })),
        // A result that cannot fit on one line.
        Some("large") => Ok(Value::String("x".repeat(
            usize::try_from(params["bytes"].as_u64().unwrap_or(0)).unwrap_or(0),
        ))),
        Some("panic") => panic!("probe panic"),
        // Test publication must wait for the same startup revocation as the real provider.
        Some("approval") => {
            if params["do"] == "publish" && !super::control::wait_started(context, cancel) {
                return Err(RpcError::cancelled());
            }
            super::approval::probe(context, params)
        }
        _ => Err(RpcError::invalid_params()),
    }
}

#[cfg(test)]
pub use fake::{Answer, Call, FakeVsCode};

#[cfg(test)]
mod fake {
    use crate::extension_host::{
        deliver_host_change,
        host::{
            Cancel, Cause, ConfigTarget, ConfigValue, Context, Folder, HostAction, Init, Level,
            OpenDialog, Snapshot, StateScope, UiMessage, VsCode, ensure_may_block,
            mark_reader_thread,
        },
        wire::{RpcError, code},
    };
    use serde_json::{Map, Value};
    use std::{
        collections::{BTreeMap, HashMap, VecDeque},
        sync::{
            Arc, Mutex, MutexGuard, PoisonError, Weak,
            mpsc::{Receiver, RecvTimeoutError},
        },
        time::Duration,
    };

    /// One recorded call, in the order the sidecar made them.
    #[derive(Clone, Debug, PartialEq)]
    pub enum Call {
        ConfigUpdate {
            key: String,
            value: Value,
            target: ConfigTarget,
        },
        StateUpdate {
            scope: StateScope,
            key: String,
            value: Value,
        },
        UiMessage(UiMessage),
        UiOpenDialog(OpenDialog),
        HostRun(HostAction),
        Log {
            level: Level,
            text: String,
        },
        McpChanged,
        PanelPost(Value),
    }

    /// Scripted answer to the next `ui_message` or `ui_open_dialog`.
    pub enum Answer {
        /// The id of a button, or the chosen path.
        Pick(String),
        Dismiss,
        Fail(RpcError),
        /// Stays open until the caller's `Cancel` fires.
        Wait,
        /// Stays open until the test sends the choice (or the `Cancel` fires).
        Later(Receiver<Option<String>>),
    }

    #[derive(Default)]
    struct Entry {
        default: Value,
        global: Option<Value>,
        workspace: Option<Value>,
        folder: Option<Value>,
    }

    struct State {
        seq: u64,
        trusted: bool,
        folders: Vec<Folder>,
        config: BTreeMap<String, Entry>,
        global_state: Map<String, Value>,
        workspace_state: Map<String, Value>,
        messages: VecDeque<Answer>,
        dialogs: VecDeque<Answer>,
        failures: HashMap<&'static str, VecDeque<RpcError>>,
        calls: Vec<Call>,
        context: Weak<Context>,
        notify: bool,
    }

    /// In-process stand-in for the shim and VS Code.
    ///
    /// Like the real shim it answers `config_update` only after the resulting
    /// `host.changed` was delivered, with the hooks running as if on the
    /// reader thread. Blocking calls apply the same lock check as `Peer`.
    pub struct FakeVsCode {
        state: Mutex<State>,
    }

    impl FakeVsCode {
        /// Trusted, one folder (`/workspace`), no settings.
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(State {
                    seq: 1,
                    trusted: true,
                    folders: vec![Folder {
                        uri: "file:///workspace".into(),
                        fs_path: "/workspace".into(),
                    }],
                    config: BTreeMap::new(),
                    global_state: Map::new(),
                    workspace_state: Map::new(),
                    messages: VecDeque::new(),
                    dialogs: VecDeque::new(),
                    failures: HashMap::new(),
                    calls: Vec::new(),
                    context: Weak::new(),
                    notify: true,
                }),
            })
        }

        fn lock(&self) -> MutexGuard<'_, State> {
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }

        /// Declares a setting of the manifest with its default. Updates to
        /// undeclared keys are rejected, as the shim does.
        pub fn declare(&self, key: &str, default: Value) -> &Self {
            self.lock()
                .config
                .entry(key.to_owned())
                .or_default()
                .default = default;
            self
        }

        pub fn set_memento(&self, scope: StateScope, key: &str, value: Value) -> &Self {
            let mut state = self.lock();
            match scope {
                StateScope::Global => state.global_state.insert(key.to_owned(), value),
                StateScope::Workspace => state.workspace_state.insert(key.to_owned(), value),
            };
            self
        }

        pub fn memento(&self, scope: StateScope, key: &str) -> Option<Value> {
            let state = self.lock();
            match scope {
                StateScope::Global => state.global_state.get(key).cloned(),
                StateScope::Workspace => state.workspace_state.get(key).cloned(),
            }
        }

        pub fn snapshot(&self) -> Snapshot {
            let state = self.lock();
            Snapshot {
                seq: state.seq,
                trusted: state.trusted,
                folders: state.folders.clone(),
                config: state
                    .config
                    .iter()
                    .map(|(key, entry)| {
                        let value = [&entry.folder, &entry.workspace, &entry.global]
                            .into_iter()
                            .flatten()
                            .next()
                            .unwrap_or(&entry.default)
                            .clone();
                        (
                            key.clone(),
                            ConfigValue {
                                value,
                                global: entry.global.clone(),
                                workspace: entry.workspace.clone(),
                                folder: entry.folder.clone(),
                            },
                        )
                    })
                    .collect(),
            }
        }

        /// `initialize` parameters for the current state.
        pub fn init(&self) -> Init {
            let snapshot = self.snapshot();
            let state = self.lock();
            Init {
                extension_version: env!("CARGO_PKG_VERSION").into(),
                extension_path: "/extension".into(),
                global_storage_path: "/storage".into(),
                exec_path: "/vscode/code".into(),
                platform: "linux".into(),
                arch: "x64".into(),
                language: "en".into(),
                machine_id: "machine".into(),
                remote_name: None,
                extensions: Vec::new(),
                global_state: state.global_state.clone(),
                workspace_state: state.workspace_state.clone(),
                snapshot,
                restart: false,
            }
        }

        /// A context wired to this fake. No `start` hook has run; tests call
        /// the hooks they need. `adjust` can change paths and flags first.
        pub fn context_with(self: &Arc<Self>, adjust: impl FnOnce(&mut Init)) -> Arc<Context> {
            let mut init = self.init();
            adjust(&mut init);
            let vscode: Arc<dyn VsCode> = self.clone();
            let context = Context::new(init, vscode);
            self.lock().context = Arc::downgrade(&context);
            context
        }

        pub fn context(self: &Arc<Self>) -> Arc<Context> {
            self.context_with(|_| {})
        }

        /// When off, changes are not delivered until [`Self::deliver`].
        pub fn set_notify(&self, notify: bool) {
            self.lock().notify = notify;
        }

        fn changed(&self, cause: Cause, keys: Vec<String>) {
            let (context, notify) = {
                let mut state = self.lock();
                state.seq += 1;
                (state.context.upgrade(), state.notify)
            };
            if let (Some(context), true) = (context, notify) {
                self.deliver_to(&context, cause, keys);
            }
        }

        fn deliver_to(&self, context: &Arc<Context>, cause: Cause, keys: Vec<String>) {
            let snapshot = self.snapshot();
            // Hooks run under the reader thread's restrictions.
            mark_reader_thread(true);
            let result = deliver_host_change(context, cause, keys, snapshot);
            mark_reader_thread(false);
            result.expect("the fake delivers increasing seq values");
        }

        /// Delivers the current snapshot as one `host.changed`.
        pub fn deliver(&self, cause: Cause, keys: &[&str]) {
            let context = self
                .lock()
                .context
                .upgrade()
                .expect("a context is attached");
            self.deliver_to(
                &context,
                cause,
                keys.iter().map(|key| (*key).to_owned()).collect(),
            );
        }

        fn store(&self, key: &str, value: &Value, target: ConfigTarget) -> bool {
            let mut state = self.lock();
            let Some(entry) = state.config.get_mut(key) else {
                return false;
            };
            let value = (!value.is_null()).then(|| value.clone());
            match target {
                ConfigTarget::Global => entry.global = value,
                ConfigTarget::Workspace => entry.workspace = value,
            }
            true
        }

        /// The user edits a setting (not recorded as a call).
        pub fn user_sets(&self, key: &str, value: Value, target: ConfigTarget) {
            assert!(self.store(key, &value, target), "undeclared setting {key}");
            self.changed(Cause::Config, vec![key.to_owned()]);
        }

        /// The user edits a folder-scoped value.
        pub fn user_sets_folder(&self, key: &str, value: Option<Value>) {
            self.lock()
                .config
                .get_mut(key)
                .expect("declared setting")
                .folder = value;
            self.changed(Cause::Config, vec![key.to_owned()]);
        }

        pub fn set_trusted(&self, trusted: bool) {
            self.lock().trusted = trusted;
            self.changed(Cause::Trust, Vec::new());
        }

        pub fn set_folders(&self, paths: &[&str]) {
            self.lock().folders = paths
                .iter()
                .map(|path| Folder {
                    uri: format!("file://{path}"),
                    fs_path: (*path).to_owned(),
                })
                .collect();
            self.changed(Cause::Folders, Vec::new());
        }

        /// Answer for the next unanswered `ui_message`. Without a script a
        /// message is dismissed (`None`).
        pub fn answer_message(&self, answer: Answer) -> &Self {
            self.lock().messages.push_back(answer);
            self
        }

        pub fn answer_dialog(&self, answer: Answer) -> &Self {
            self.lock().dialogs.push_back(answer);
            self
        }

        /// Makes the next call of `method` (`"config.update"`,
        /// `"state.update"`, `"ui.message"`, `"ui.openDialog"`, `"host.run"`)
        /// fail with `error` without any effect.
        pub fn fail_next(&self, method: &'static str, error: RpcError) -> &Self {
            self.lock()
                .failures
                .entry(method)
                .or_default()
                .push_back(error);
            self
        }

        pub fn calls(&self) -> Vec<Call> {
            self.lock().calls.clone()
        }

        pub fn take_calls(&self) -> Vec<Call> {
            std::mem::take(&mut self.lock().calls)
        }

        pub fn logs(&self) -> Vec<String> {
            self.lock()
                .calls
                .iter()
                .filter_map(|call| match call {
                    Call::Log { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        }

        /// Records a blocking call and takes its injected failure, if any.
        fn enter(&self, method: &'static str, call: Call) -> Result<(), RpcError> {
            ensure_may_block(method)?;
            let mut state = self.lock();
            state.calls.push(call);
            match state.failures.get_mut(method).and_then(VecDeque::pop_front) {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }

        fn resolve(answer: Option<Answer>, cancel: &Cancel) -> Result<Option<String>, RpcError> {
            match answer {
                None | Some(Answer::Dismiss) => Ok(None),
                Some(Answer::Pick(choice)) => Ok(Some(choice)),
                Some(Answer::Fail(error)) => Err(error),
                Some(Answer::Wait) => {
                    while !cancel.wait(Duration::from_secs(3600)) {}
                    Err(RpcError::cancelled())
                }
                Some(Answer::Later(choice)) => loop {
                    if cancel.is_cancelled() {
                        return Err(RpcError::cancelled());
                    }
                    match choice.recv_timeout(Duration::from_millis(2)) {
                        Ok(choice) => return Ok(choice),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return Ok(None),
                    }
                },
            }
        }
    }

    impl VsCode for FakeVsCode {
        fn config_update(
            &self,
            key: &str,
            value: &Value,
            target: ConfigTarget,
        ) -> Result<(), RpcError> {
            self.enter(
                "config.update",
                Call::ConfigUpdate {
                    key: key.to_owned(),
                    value: value.clone(),
                    target,
                },
            )?;
            if !self.store(key, value, target) {
                return Err(RpcError::new(code::REJECTED, "unknown setting"));
            }
            self.changed(Cause::Config, vec![key.to_owned()]);
            Ok(())
        }

        fn state_update(
            &self,
            scope: StateScope,
            key: &str,
            value: &Value,
        ) -> Result<(), RpcError> {
            self.enter(
                "state.update",
                Call::StateUpdate {
                    scope,
                    key: key.to_owned(),
                    value: value.clone(),
                },
            )?;
            if !key.starts_with("agentdesklink.") {
                return Err(RpcError::new(code::REJECTED, "foreign memento key"));
            }
            let mut state = self.lock();
            let memento = match scope {
                StateScope::Global => &mut state.global_state,
                StateScope::Workspace => &mut state.workspace_state,
            };
            if value.is_null() {
                memento.remove(key);
            } else {
                memento.insert(key.to_owned(), value.clone());
            }
            Ok(())
        }

        fn ui_message(
            &self,
            message: &UiMessage,
            cancel: &Cancel,
        ) -> Result<Option<String>, RpcError> {
            self.enter("ui.message", Call::UiMessage(message.clone()))?;
            let answer = self.lock().messages.pop_front();
            let picked = Self::resolve(answer, cancel)?;
            if let Some(id) = &picked {
                assert!(
                    message.items.iter().any(|item| &item.id == id),
                    "the script picks {id}, which the message does not offer"
                );
            }
            Ok(picked)
        }

        fn ui_open_dialog(
            &self,
            dialog: &OpenDialog,
            cancel: &Cancel,
        ) -> Result<Option<String>, RpcError> {
            self.enter("ui.openDialog", Call::UiOpenDialog(dialog.clone()))?;
            let answer = self.lock().dialogs.pop_front();
            Self::resolve(answer, cancel)
        }

        fn host_run(&self, action: &HostAction) -> Result<(), RpcError> {
            self.enter("host.run", Call::HostRun(action.clone()))
        }

        fn log(&self, level: Level, text: &str) {
            self.lock().calls.push(Call::Log {
                level,
                text: text.to_owned(),
            });
        }

        fn mcp_changed(&self) {
            self.lock().calls.push(Call::McpChanged);
        }

        fn panel_post(&self, message: &Value) {
            self.lock().calls.push(Call::PanelPost(message.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::{
        host::{Cause, ConfigTarget, HostAction, Lane, Level, StateScope, UiItem, UiMessage},
        wire::code,
    };
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::mpsc::channel,
    };

    fn confirm() -> UiMessage {
        UiMessage {
            level: Level::Warning,
            text: "Allow?".into(),
            modal: true,
            detail: None,
            items: vec![UiItem {
                id: "yes".into(),
                title: "Yes".into(),
                close: false,
            }],
        }
    }

    #[test]
    fn a_setting_written_by_the_sidecar_is_in_the_snapshot_before_the_call_returns() {
        let fake = FakeVsCode::new();
        fake.declare("enabled", json!(false))
            .declare("browserOrigins", json!([]));
        let context = fake.context();
        assert_eq!(context.seq(), 1);
        context
            .vscode
            .config_update("enabled", &json!(true), ConfigTarget::Workspace)
            .unwrap();
        let (seq, entry) = context
            .state
            .with(|host| (host.snapshot.seq, host.snapshot.config["enabled"].clone()));
        assert_eq!(seq, 2);
        assert_eq!(entry.value, json!(true));
        assert_eq!((entry.global, entry.workspace), (None, Some(json!(true))));
        // Removing the workspace value falls back to the default.
        context
            .vscode
            .config_update("enabled", &Value::Null, ConfigTarget::Workspace)
            .unwrap();
        assert_eq!(
            context
                .state
                .with(|host| host.snapshot.config["enabled"].value.clone()),
            json!(false)
        );
        let rejected =
            context
                .vscode
                .config_update("notInManifest", &json!(1), ConfigTarget::Global);
        assert!(rejected.unwrap_err().is(code::REJECTED));
        assert_eq!(fake.calls().len(), 3);
    }

    #[test]
    fn scope_precedence_trust_and_folders_follow_vs_code() {
        let fake = FakeVsCode::new();
        fake.declare("operationMode", json!("guarded"));
        let context = fake.context();
        fake.user_sets("operationMode", json!("global"), ConfigTarget::Global);
        fake.user_sets("operationMode", json!("workspace"), ConfigTarget::Workspace);
        assert_eq!(fake.snapshot().config["operationMode"].value, "workspace");
        fake.user_sets_folder("operationMode", Some(json!("folder")));
        assert_eq!(fake.snapshot().config["operationMode"].value, "folder");
        fake.set_trusted(false);
        fake.set_folders(&[]);
        let (seq, trusted, folders) = context.state.with(|host| {
            (
                host.snapshot.seq,
                host.snapshot.trusted,
                host.snapshot.folders.len(),
            )
        });
        assert_eq!((seq, trusted, folders), (6, false, 0));
        assert!(fake.calls().is_empty(), "user edits are not sidecar calls");
    }

    #[test]
    fn held_back_changes_arrive_with_deliver() {
        let fake = FakeVsCode::new();
        fake.declare("enabled", json!(false));
        let context = fake.context();
        fake.set_notify(false);
        fake.user_sets("enabled", json!(true), ConfigTarget::Global);
        assert_eq!(context.seq(), 1);
        fake.deliver(Cause::Config, &["enabled"]);
        assert_eq!(context.seq(), 2);
    }

    #[test]
    fn mementos_are_mirrored_and_foreign_keys_are_rejected() {
        let fake = FakeVsCode::new();
        fake.set_memento(
            StateScope::Global,
            "agentdesklink.installedBrowser",
            json!("chrome"),
        );
        let context = fake.context();
        assert_eq!(
            context
                .state
                .with(|host| host.global_state["agentdesklink.installedBrowser"].clone()),
            "chrome"
        );
        context
            .update_state(
                StateScope::Workspace,
                "agentdesklink.permissionDefaults.v011",
                json!({"a": 1}),
            )
            .unwrap();
        context
            .update_state(
                StateScope::Global,
                "agentdesklink.installedBrowser",
                Value::Null,
            )
            .unwrap();
        assert!(context.state.with(|host| host.global_state.is_empty()));
        assert_eq!(
            fake.memento(
                StateScope::Workspace,
                "agentdesklink.permissionDefaults.v011"
            ),
            Some(json!({"a": 1}))
        );
        assert_eq!(
            fake.memento(StateScope::Global, "agentdesklink.installedBrowser"),
            None
        );
        let foreign = context.update_state(StateScope::Global, "other.key", json!(1));
        assert!(foreign.unwrap_err().is(code::REJECTED));
        assert!(
            context
                .state
                .with(|host| !host.global_state.contains_key("other.key"))
        );
    }

    #[test]
    fn modals_follow_the_script_and_can_be_withdrawn() {
        let fake = FakeVsCode::new();
        let context = fake.context();
        let never = Cancel::new();
        fake.answer_message(Answer::Pick("yes".into()))
            .answer_message(Answer::Fail(RpcError::failed("boom")))
            .answer_message(Answer::Wait);
        assert_eq!(
            context.vscode.ui_message(&confirm(), &never),
            Ok(Some("yes".into()))
        );
        assert!(
            context
                .vscode
                .ui_message(&confirm(), &never)
                .unwrap_err()
                .is(code::FAILED)
        );
        // A waiting modal ends when its token fires (revocation, expiry).
        let withdraw = Cancel::new();
        let (done, waited) = channel();
        {
            let (context, withdraw) = (Arc::clone(&context), withdraw.clone());
            context.clone().lanes.spawn(Lane::ApprovalModal, move || {
                let _ = done.send(context.vscode.ui_message(&confirm(), &withdraw));
            });
        }
        assert!(waited.recv_timeout(Duration::from_millis(50)).is_err());
        withdraw.cancel();
        let result = waited.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(result.unwrap_err().is(code::CANCELLED));
        // Unscripted messages are dismissed.
        assert_eq!(context.vscode.ui_message(&confirm(), &never), Ok(None));

        // An answer the test sends later.
        let (choose, choice) = channel();
        fake.answer_message(Answer::Later(choice));
        let (done, waited) = channel();
        {
            let context = Arc::clone(&context);
            thread::spawn(move || {
                let _ = done.send(context.vscode.ui_message(&confirm(), &Cancel::new()));
            });
        }
        choose.send(Some("yes".to_owned())).unwrap();
        assert_eq!(
            waited.recv_timeout(Duration::from_secs(10)).unwrap(),
            Ok(Some("yes".into()))
        );
    }

    #[test]
    fn injected_failures_have_no_effect_and_are_recorded() {
        let fake = FakeVsCode::new();
        fake.declare("enabled", json!(false));
        let context = fake.context();
        fake.fail_next("config.update", RpcError::failed("disk full"))
            .fail_next("host.run", RpcError::timeout());
        let failed = context
            .vscode
            .config_update("enabled", &json!(true), ConfigTarget::Global);
        assert!(failed.unwrap_err().is(code::FAILED));
        assert_eq!(context.seq(), 1);
        assert_eq!(fake.snapshot().config["enabled"].value, json!(false));
        assert!(
            context
                .vscode
                .host_run(&HostAction::ReloadWindow)
                .unwrap_err()
                .is(code::TIMEOUT)
        );
        context.vscode.host_run(&HostAction::ReloadWindow).unwrap();
        context.log.warn("careful");
        context.vscode.mcp_changed();
        assert_eq!(fake.logs(), ["careful"]);
        assert_eq!(fake.take_calls().len(), 5);
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn the_fake_refuses_blocking_calls_under_the_state_lock() {
        let fake = FakeVsCode::new();
        let context = fake.context();
        let refused = catch_unwind(AssertUnwindSafe(|| {
            context
                .state
                .with(|_| context.vscode.host_run(&HostAction::ShowLog).is_err())
        }));
        assert!(refused.unwrap_or(true));
        assert!(fake.calls().is_empty());
        // Notifications are fine there.
        context.state.with(|_| context.vscode.mcp_changed());
        assert_eq!(fake.calls(), [Call::McpChanged]);
    }
}
