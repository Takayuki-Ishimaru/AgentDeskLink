//! A stand-in for the shim: starts the real `agentdesklink --host-extension`
//! and speaks `docs/EXTENSION_HOST_PROTOCOL.md` with it over pipes.
//!
//! Include it with `#[path = "support/vscode_peer.rs"] mod vscode_peer;`.
//! `VsCodePeer` gives raw access to the wire (send any bytes, read every
//! message); `Shim` is a small model of VS Code (scoped settings, mementos,
//! scripted modals) that can answer the sidecar's requests automatically, so
//! feature tests only state what the user does and what they expect.
#![allow(dead_code)]

use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};

pub const PROTOCOL: u64 = 1;
pub const MAX_LINE_BYTES: usize = 1024 * 1024;
/// Patience for anything that should happen promptly.
pub const WAIT: Duration = Duration::from_secs(20);
/// The contract for ending after the input closed.
pub const EXIT_DEADLINE: Duration = Duration::from_millis(1500);

#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    Request {
        id: u64,
        method: String,
        params: Value,
    },
    /// `Err` holds the whole `error` object (`code`, `message`).
    Response {
        id: u64,
        result: Result<Value, Value>,
    },
    Notification {
        method: String,
        params: Value,
    },
}

impl Message {
    fn parse(line: &str) -> Self {
        let value: Value = serde_json::from_str(line)
            .unwrap_or_else(|_| panic!("the sidecar wrote a line that is not JSON: {line:?}"));
        let id = value.get("id").map(|id| {
            id.as_u64()
                .filter(|id| *id >= 1)
                .unwrap_or_else(|| panic!("invalid id in {line}"))
        });
        match (id, value.get("method")) {
            (Some(id), Some(method)) => Self::Request {
                id,
                method: method.as_str().expect("method is a string").to_owned(),
                params: value.get("params").cloned().unwrap_or(Value::Null),
            },
            (None, Some(method)) => Self::Notification {
                method: method.as_str().expect("method is a string").to_owned(),
                params: value.get("params").cloned().unwrap_or(Value::Null),
            },
            (Some(id), None) => {
                let result = match (value.get("result"), value.get("error")) {
                    (Some(result), None) => Ok(result.clone()),
                    (None, Some(error)) => {
                        assert!(
                            error["code"].is_string() && error["message"].is_string(),
                            "error without code and message: {line}"
                        );
                        Err(error.clone())
                    }
                    _ => panic!("response needs exactly one of result and error: {line}"),
                };
                Self::Response { id, result }
            }
            (None, None) => panic!("neither request, response nor notification: {line}"),
        }
    }
}

/// One setting with VS Code's scopes.
#[derive(Clone, Debug, Default)]
pub struct Setting {
    pub default: Value,
    pub global: Option<Value>,
    pub workspace: Option<Value>,
    pub folder: Option<Value>,
}

/// What a scripted modal or dialog does.
#[derive(Clone, Debug)]
pub enum Reply {
    /// Answer with this result (`null`, a button id or a path).
    Result(Value),
    Error {
        code: String,
        message: String,
    },
    /// Leave the request unanswered; the test answers or lets it be cancelled.
    Hold,
}

/// A small model of VS Code as the shim presents it.
#[derive(Clone, Debug)]
pub struct Shim {
    pub seq: u64,
    pub trusted: bool,
    /// `(uri, fsPath)`.
    pub folders: Vec<(String, String)>,
    /// Keys without the `agentdesklink.` prefix.
    pub config: BTreeMap<String, Setting>,
    pub global_state: Map<String, Value>,
    pub workspace_state: Map<String, Value>,
    pub messages: VecDeque<Reply>,
    pub dialogs: VecDeque<Reply>,
    /// Scripted failures per method, taken before any effect.
    pub failures: HashMap<String, VecDeque<(String, String)>>,
    /// Every request and notification the sidecar sent, in order.
    pub seen: Vec<(String, Value)>,
}

fn fresh_profile() -> Map<String, Value> {
    let mut state = Map::new();
    state.insert(
        "agentdesklink.permissionDefaults.v011".into(),
        Value::String("fresh".into()),
    );
    state
}

impl Default for Shim {
    fn default() -> Self {
        Self {
            seq: 1,
            trusted: true,
            folders: vec![("file:///workspace".into(), "/workspace".into())],
            config: BTreeMap::new(),
            // A fresh installation: without the profile every start would
            // write it, racing the test's own expectations.
            global_state: fresh_profile(),
            workspace_state: fresh_profile(),
            messages: VecDeque::new(),
            dialogs: VecDeque::new(),
            failures: HashMap::new(),
            seen: Vec::new(),
        }
    }
}

impl Shim {
    pub fn declare(&mut self, key: &str, default: Value) -> &mut Self {
        self.config.entry(key.to_owned()).or_default().default = default;
        self
    }

    pub fn snapshot(&self) -> Value {
        let config: Map<String, Value> = self
            .config
            .iter()
            .map(|(key, setting)| {
                let value = [&setting.folder, &setting.workspace, &setting.global]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or(&setting.default);
                (
                    key.clone(),
                    json!({
                        "value": value,
                        "global": setting.global,
                        "workspace": setting.workspace,
                        "folder": setting.folder,
                    }),
                )
            })
            .collect();
        let folders: Vec<_> = self
            .folders
            .iter()
            .map(|(uri, path)| json!({"uri": uri, "fsPath": path}))
            .collect();
        json!({"seq": self.seq, "trusted": self.trusted, "folders": folders, "config": config})
    }

    fn refuse(code: &str, message: &str) -> Reply {
        Reply::Error {
            code: code.to_owned(),
            message: message.to_owned(),
        }
    }

    /// Applies one request of the sidecar as the shim would. The second value
    /// lists the settings that changed (a `host.changed` is then due before
    /// the response).
    pub fn apply(&mut self, method: &str, params: &Value) -> (Reply, Option<Vec<String>>) {
        if let Some((code, message)) = self.failures.get_mut(method).and_then(VecDeque::pop_front) {
            return (Reply::Error { code, message }, None);
        }
        match method {
            "config.update" => {
                let key = params["key"].as_str().unwrap_or_default();
                let value = (!params["value"].is_null()).then(|| params["value"].clone());
                let Some(setting) = self.config.get_mut(key) else {
                    return (Self::refuse("rejected", "unknown setting"), None);
                };
                let slot = match params["target"].as_str() {
                    Some("global") => &mut setting.global,
                    Some("workspace") => &mut setting.workspace,
                    _ => return (Self::refuse("rejected", "unknown target"), None),
                };
                // VS Code reports no change when the stored value is the same.
                if *slot == value {
                    return (Reply::Result(Value::Null), None);
                }
                *slot = value;
                self.seq += 1;
                (Reply::Result(Value::Null), Some(vec![key.to_owned()]))
            }
            "state.update" => {
                let key = params["key"].as_str().unwrap_or_default();
                if !key.starts_with("agentdesklink.") {
                    return (Self::refuse("rejected", "foreign memento key"), None);
                }
                let memento = match params["scope"].as_str() {
                    Some("global") => &mut self.global_state,
                    Some("workspace") => &mut self.workspace_state,
                    _ => return (Self::refuse("rejected", "unknown scope"), None),
                };
                if params["value"].is_null() {
                    memento.remove(key);
                } else {
                    memento.insert(key.to_owned(), params["value"].clone());
                }
                (Reply::Result(Value::Null), None)
            }
            "ui.message" => (
                self.messages
                    .pop_front()
                    .unwrap_or(Reply::Result(Value::Null)),
                None,
            ),
            "ui.openDialog" => (
                self.dialogs
                    .pop_front()
                    .unwrap_or(Reply::Result(Value::Null)),
                None,
            ),
            "host.run" => match params["action"].as_str() {
                Some("openSettings" | "focusPanel" | "reloadWindow" | "showLog") => {
                    (Reply::Result(Value::Null), None)
                }
                Some("installVsix") if params["path"].is_string() => {
                    (Reply::Result(Value::Null), None)
                }
                _ => (Self::refuse("rejected", "unknown action"), None),
            },
            _ => (Self::refuse("unknown_method", "unknown method"), None),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Enables `$/probe` (`ADL_EXTENSION_HOST_PROBE=1`).
    pub probe: bool,
    pub trace: Option<PathBuf>,
    pub restart: bool,
    pub env: Vec<(String, String)>,
    pub extension_path: String,
    pub global_storage_path: String,
    /// Keeps the default storage directory (one per `Options`) alive.
    pub storage_guard: Option<Arc<tempfile::TempDir>>,
    /// Answer the sidecar's requests from `shim` while waiting.
    pub auto: bool,
    pub shim: Shim,
}

impl Default for Options {
    fn default() -> Self {
        let storage = Arc::new(tempfile::tempdir().expect("a temporary storage directory"));
        Self {
            probe: false,
            trace: None,
            restart: false,
            env: Vec::new(),
            extension_path: "/extension".into(),
            global_storage_path: storage.path().to_string_lossy().into_owned(),
            storage_guard: Some(storage),
            auto: true,
            shim: Shim::default(),
        }
    }
}

pub struct VsCodePeer {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<String>,
    stderr: Arc<Mutex<String>>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    next_id: u64,
    backlog: VecDeque<Message>,
    /// The sidecar closed its output.
    pub closed: bool,
    /// How many responses arrived per request id (a second one is a defect).
    pub responses: HashMap<u64, usize>,
    pub auto: bool,
    pub shim: Shim,
    options: Options,
}

impl VsCodePeer {
    /// Starts the sidecar without sending anything.
    pub fn spawn(options: Options) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .arg("--host-extension")
            .env_remove("ADL_EXTENSION_HOST_TRACE")
            .env_remove("ADL_EXTENSION_HOST_PROBE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if options.probe {
            command.env("ADL_EXTENSION_HOST_PROBE", "1");
        }
        if let Some(trace) = &options.trace {
            command.env("ADL_EXTENSION_HOST_TRACE", trace);
        }
        for (key, value) in &options.env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("the sidecar starts");
        let (sender, output) = channel();
        let stdout = child.stdout.take().unwrap();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let reader_gate = Arc::clone(&gate);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let (paused, resumed) = &*reader_gate;
                let mut paused = paused.lock().unwrap();
                while *paused {
                    paused = resumed.wait(paused).unwrap();
                }
                drop(paused);
                let Ok(line) = line else { return };
                assert!(
                    line.len() <= MAX_LINE_BYTES,
                    "the sidecar exceeded the line limit"
                );
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut pipe = child.stderr.take().unwrap();
        let sink = Arc::clone(&stderr);
        thread::spawn(move || {
            let mut bytes = [0_u8; 4096];
            while let Ok(count @ 1..) = pipe.read(&mut bytes) {
                sink.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&bytes[..count]));
            }
        });
        Self {
            input: child.stdin.take(),
            child,
            output,
            stderr,
            gate,
            next_id: 1,
            backlog: VecDeque::new(),
            closed: false,
            responses: HashMap::new(),
            auto: options.auto,
            shim: options.shim.clone(),
            options,
        }
    }

    /// Starts the sidecar and completes `initialize`.
    pub fn start(options: Options) -> Self {
        let mut peer = Self::spawn(options);
        let params = peer.initialize_params();
        let result = peer
            .call("initialize", params)
            .expect("initialize succeeds");
        assert_eq!(result["protocol"], PROTOCOL);
        peer
    }

    pub fn initialize_params(&self) -> Value {
        json!({
            "protocol": PROTOCOL,
            "extensionVersion": env!("CARGO_PKG_VERSION"),
            "extensionPath": self.options.extension_path,
            "globalStoragePath": self.options.global_storage_path,
            "execPath": "/vscode/code",
            "platform": "linux",
            "arch": "x64",
            "language": "en",
            "machineId": "test-machine",
            "remoteName": null,
            "extensions": ["anthropic.claude-code"],
            "globalState": self.shim.global_state,
            "workspaceState": self.shim.workspace_state,
            "snapshot": self.shim.snapshot(),
            "restart": self.options.restart,
        })
    }

    /// Writes bytes as they are. Fails when the sidecar no longer reads.
    pub fn send_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let input = self.input.as_mut().expect("input is open");
        input.write_all(bytes)?;
        input.flush()
    }

    pub fn send(&mut self, message: &Value) {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        self.send_bytes(&line).expect("the sidecar reads its input");
    }

    /// Sends a request and returns its id.
    pub fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"id": id, "method": method, "params": params}));
        id
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"method": method, "params": params}));
    }

    pub fn cancel(&mut self, id: u64) {
        self.notify("$/cancel", json!({"id": id}));
    }

    pub fn respond(&mut self, id: u64, result: Value) {
        self.send(&json!({"id": id, "result": result}));
    }

    pub fn respond_error(&mut self, id: u64, code: &str, message: &str) {
        self.send(&json!({"id": id, "error": {"code": code, "message": message}}));
    }

    fn reply(&mut self, id: u64, reply: Reply) {
        match reply {
            Reply::Result(result) => self.respond(id, result),
            Reply::Error { code, message } => self.respond_error(id, &code, &message),
            Reply::Hold => {}
        }
    }

    /// The user (or VS Code) changed something: bumps `seq` and sends
    /// `host.changed` with the model's snapshot.
    pub fn host_changed(&mut self, cause: &str, keys: &[&str]) {
        self.shim.seq += 1;
        self.send_host_changed(cause, keys.iter().map(|key| (*key).to_owned()).collect());
    }

    fn send_host_changed(&mut self, cause: &str, keys: Vec<String>) {
        let params = json!({
            "seq": self.shim.seq, "cause": cause, "keys": keys, "snapshot": self.shim.snapshot(),
        });
        self.notify("host.changed", params);
    }

    /// Reads the next message from the sidecar, ignoring the backlog. `None`
    /// when nothing arrives in time or the sidecar closed its output.
    fn read(&mut self, timeout: Duration) -> Option<Message> {
        let line = match self.output.recv_timeout(timeout) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => return None,
            Err(RecvTimeoutError::Disconnected) => {
                self.closed = true;
                return None;
            }
        };
        let message = Message::parse(&line);
        match &message {
            Message::Response { id, .. } => {
                assert!(
                    *id < self.next_id,
                    "response to a request never sent: {line}"
                );
                let count = self.responses.entry(*id).or_default();
                *count += 1;
                assert_eq!(*count, 1, "second response to request {id}");
            }
            Message::Request { method, params, .. } | Message::Notification { method, params } => {
                self.shim.seen.push((method.clone(), params.clone()));
            }
        }
        Some(message)
    }

    /// Returns the next message in arrival order (backlog first). Requests
    /// are not answered automatically here.
    pub fn next(&mut self, timeout: Duration) -> Option<Message> {
        self.backlog.pop_front().or_else(|| self.read(timeout))
    }

    /// Waits for the first message that `wanted` accepts. Other messages go
    /// to the backlog, except requests the model answers when `auto` is on.
    pub fn wait_for(&mut self, what: &str, mut wanted: impl FnMut(&Message) -> bool) -> Message {
        if let Some(index) = self.backlog.iter().position(&mut wanted) {
            return self.backlog.remove(index).unwrap();
        }
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_else(|| {
                    panic!("timed out waiting for {what}; stderr: {}", self.stderr())
                });
            let Some(message) = self.read(left) else {
                assert!(
                    !self.closed,
                    "the sidecar closed its output while the test waited for {what}; stderr: {}",
                    self.stderr()
                );
                continue;
            };
            if wanted(&message) {
                return message;
            }
            if let (true, Message::Request { id, method, params }) = (self.auto, &message) {
                let (reply, changed) = self.shim.apply(method, params);
                // Like VS Code, announce the change before the update resolves.
                if let Some(keys) = changed {
                    self.send_host_changed("config", keys);
                }
                if !matches!(reply, Reply::Hold) {
                    self.reply(*id, reply);
                    continue;
                }
            }
            self.backlog.push_back(message);
        }
    }

    /// Waits for the response to request `id`.
    pub fn response(&mut self, id: u64) -> Result<Value, Value> {
        match self.wait_for(
            "a response",
            |message| matches!(message, Message::Response { id: other, .. } if *other == id),
        ) {
            Message::Response { result, .. } => result,
            _ => unreachable!(),
        }
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.request(method, params);
        self.response(id)
    }

    /// Waits for a request of the sidecar with this method; the test answers.
    pub fn expect_request(&mut self, method: &str) -> (u64, Value) {
        let auto = std::mem::replace(&mut self.auto, false);
        let message = self.wait_for(
            method,
            |message| matches!(message, Message::Request { method: other, .. } if other == method),
        );
        self.auto = auto;
        match message {
            Message::Request { id, params, .. } => (id, params),
            _ => unreachable!(),
        }
    }

    pub fn expect_notification(&mut self, method: &str) -> Value {
        match self.wait_for(method, |message| {
            matches!(message, Message::Notification { method: other, .. } if other == method)
        }) {
            Message::Notification { params, .. } => params,
            _ => unreachable!(),
        }
    }

    /// `$/probe` with the given operation (needs `Options::probe`).
    pub fn probe(&mut self, params: Value) -> Result<Value, Value> {
        self.call("$/probe", params)
    }

    /// Takes the input pipe, for a test that writes from another thread.
    pub fn take_input(&mut self) -> ChildStdin {
        self.input.take().expect("input is open")
    }

    pub fn restore_input(&mut self, input: ChildStdin) {
        self.input = Some(input);
    }

    /// Stops reading the sidecar's output, as a stalled extension host would.
    /// The pipe fills up and the sidecar's writer blocks. At most one line
    /// that was already being read still arrives.
    pub fn pause_output(&mut self) {
        *self.gate.0.lock().unwrap() = true;
    }

    pub fn resume_output(&mut self) {
        *self.gate.0.lock().unwrap() = false;
        self.gate.1.notify_all();
    }

    pub fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Closes the sidecar's standard input (end of input).
    pub fn close_input(&mut self) {
        self.input = None;
    }

    /// Waits for the process to end. `None` when it is still running.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("the sidecar can be polled") {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for the exit and returns its code; panics when it does not end.
    pub fn exit_code(&mut self, timeout: Duration) -> i32 {
        let status = self
            .wait_exit(timeout)
            .unwrap_or_else(|| panic!("the sidecar is still running; stderr: {}", self.stderr()));
        status.code().expect("the sidecar exits with a code")
    }

    pub fn stderr(&self) -> String {
        // The reader thread may lag the exit by a moment.
        thread::sleep(Duration::from_millis(50));
        self.stderr.lock().unwrap().clone()
    }

    /// Everything the sidecar still had to say before it closed its output.
    pub fn drain(&mut self) -> Vec<Message> {
        let mut messages: Vec<_> = self.backlog.drain(..).collect();
        let deadline = Instant::now() + WAIT;
        while !self.closed && Instant::now() < deadline {
            if let Some(message) = self.read(Duration::from_millis(100)) {
                messages.push(message);
            }
        }
        assert!(self.closed, "the sidecar did not close its output");
        messages
    }
}

impl Drop for VsCodePeer {
    fn drop(&mut self) {
        self.resume_output();
        self.input = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
