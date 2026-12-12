//! Shared fixtures for the desktop contract tests: a scripted fake desktop
//! helper (see `fake_desktop_helper.rs`), an MCP stdio client that can have
//! several calls in flight, and an HTTP approval broker double.
#![allow(dead_code)]

use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};

pub const HELPER: &str = env!("CARGO_BIN_EXE_adl-fake-desktop-helper");

pub fn windows() -> bool {
    cfg!(windows)
}

/// A scripted desktop helper plus the files and configuration that point the
/// engine at it. Every test owns its own directory, script and log.
pub struct Fake {
    pub dir: PathBuf,
    pub script_path: PathBuf,
    pub log_path: PathBuf,
    pub spec: Value,
}

impl Fake {
    pub fn new(dir: &Path) -> Self {
        let dir = dir.canonicalize().unwrap();
        let log_path = dir.join("helper-log.jsonl");
        let fake = Self {
            script_path: dir.join("helper-script.json"),
            spec: json!({"log": log_path}),
            log_path,
            dir,
        };
        fake.save();
        fake
    }

    /// Merges top-level script keys. `ops` is replaced per operation.
    pub fn script(mut self, patch: Value) -> Self {
        self.patch(patch);
        self
    }

    pub fn patch(&mut self, patch: Value) {
        for (key, value) in patch.as_object().unwrap() {
            if key == "ops" {
                for (op, steps) in value.as_object().unwrap() {
                    self.spec["ops"][op] = steps.clone();
                }
            } else if value.is_null() {
                self.spec.as_object_mut().unwrap().remove(key);
            } else {
                self.spec[key] = value.clone();
            }
        }
        self.save();
    }

    /// Replaces the script between two calls. The helper re-reads it on every
    /// request, so this is how a test changes the native revision or adds a step.
    pub fn update(&mut self, patch: Value) {
        self.patch(patch);
    }

    fn save(&self) {
        let temporary = self.script_path.with_extension("tmp");
        std::fs::write(&temporary, self.spec.to_string()).unwrap();
        std::fs::rename(&temporary, &self.script_path).unwrap();
    }

    pub fn controls(&self) -> PathBuf {
        self.dir.join("controls.json")
    }

    /// Writes `native.json` for `--config` with a desktop section pointing at
    /// the fake helper. `desktop` is merged over the defaults.
    pub fn config(&self, desktop: Value) -> PathBuf {
        let mut section = json!({
            "helper": HELPER,
            "applicationId": "fixture",
            "applicationPath": self.script_path,
            "operationMode": "read_only",
        });
        for (key, value) in desktop.as_object().unwrap() {
            section[key] = value.clone();
        }
        let path = self.dir.join("native.json");
        std::fs::write(&path, json!({"desktop": section}).to_string()).unwrap();
        path
    }

    pub fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// Requests in the order the helper received them.
    pub fn requests(&self) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == "arrived")
            .map(|event| event["request"].clone())
            .collect()
    }

    pub fn ops(&self, op: &str) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|request| request["op"] == op)
            .collect()
    }

    pub fn launches(&self) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == "launch")
            .collect()
    }

    pub fn count(&self, op: &str) -> usize {
        self.ops(op).len()
    }

    /// Waits until the helper has logged `event` at least `times` times.
    pub fn wait_event(&self, event: &str, times: usize) -> Vec<Value> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let found: Vec<_> = self
                .events()
                .into_iter()
                .filter(|row| row["event"] == event)
                .collect();
            if found.len() >= times {
                return found;
            }
            assert!(Instant::now() < until, "helper never logged {event}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn wait_request(&self, op: &str, times: usize) -> Vec<Value> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let found = self.ops(op);
            if found.len() >= times {
                return found;
            }
            assert!(Instant::now() < until, "helper never received {op}");
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// An MCP stdio client with independent `send` and `wait`, so a test can keep
/// several tool calls in flight and cancel one of them.
pub struct Client {
    pub child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    stash: Vec<Value>,
    next: u64,
}

impl Client {
    pub fn launch(config: Option<&Path>, dir: &Path, fake: Option<&Fake>) -> Self {
        Self::launch_with(config, dir, fake, &[])
    }

    pub fn launch_with(
        config: Option<&Path>,
        dir: &Path,
        fake: Option<&Fake>,
        env: &[(&str, &str)],
    ) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .current_dir(dir)
            .env("PATH", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(config) = config {
            command.arg("--config").arg(config);
        }
        for key in [
            "ADL_BROWSER_EXECUTABLE",
            "ADL_MCP_PERMISSIONS",
            "ADL_MCP_RUNTIME_SETTINGS",
            "ADL_OPERATION_CONTROL",
            "ADL_OPERATION_EPOCH",
            "ADL_APPROVAL_URL",
            "ADL_APPROVAL_TOKEN",
            "ADL_APPROVAL_EPOCH",
            "ADL_NATIVE_BROWSER_JAVASCRIPT",
            "ADL_BUNDLED_HELPER_PATH",
            "ADL_BUNDLED_HELPER_SHA256",
        ] {
            command.env_remove(key);
        }
        if let Some(fake) = fake {
            command.env("FAKE_DESKTOP_SCRIPT", &fake.script_path);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn the native server");
        let input = child.stdin.take();
        let stream = child.stdout.take().unwrap();
        let (sender, output) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let value = serde_json::from_str::<Value>(&line).expect("MCP stdout is JSON");
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            output,
            stash: Vec::new(),
            next: 0,
        };
        client.initialize();
        client
    }

    fn write(&mut self, message: Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }

    fn initialize(&mut self) {
        let id = self.send(
            "initialize",
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"desktop-contract","version":"1"},"capabilities":{}}),
        );
        let init = self.wait(id);
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    }

    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let id = self.next;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        id
    }

    pub fn send_call(&mut self, name: &str, args: Value) -> u64 {
        self.send("tools/call", json!({"name":name,"arguments":args}))
    }

    pub fn cancel(&mut self, id: u64) {
        self.write(json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":id,"reason":"test"}}));
    }

    pub fn wait(&mut self, id: u64) -> Value {
        self.wait_for(id, Duration::from_secs(40))
    }

    pub fn wait_for(&mut self, id: u64, limit: Duration) -> Value {
        if let Some(index) = self.stash.iter().position(|reply| reply["id"] == id) {
            return self.stash.remove(index);
        }
        let until = Instant::now() + limit;
        loop {
            let left = until
                .checked_duration_since(Instant::now())
                .unwrap_or_default();
            let reply = self
                .output
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no reply to request {id}"));
            if reply["id"] == id {
                return reply;
            }
            self.stash.push(reply);
        }
    }

    pub fn text(wire: &Value) -> Value {
        serde_json::from_str(
            wire["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("tool content: {wire}")),
        )
        .unwrap()
    }

    pub fn wire(&mut self, name: &str, args: Value) -> Value {
        let id = self.send_call(name, args);
        self.wait(id)
    }

    pub fn call(&mut self, name: &str, args: Value) -> Value {
        Self::text(&self.wire(name, args))
    }

    pub fn finish(&mut self) -> Option<bool> {
        self.input.take();
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status.success());
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    // --- desktop conveniences -------------------------------------------

    /// Lists desktop targets and returns the first target id.
    pub fn first_target(&mut self) -> String {
        let targets = self.call("adl_targets", json!({"surface":"desktop"}));
        targets["targets"][0]["target_id"]
            .as_str()
            .unwrap_or_else(|| panic!("no desktop target: {targets}"))
            .to_owned()
    }

    pub fn open_desktop(&mut self, target: &str, mode: &str) -> Value {
        self.call("adl_open", json!({"target_id":target,"mode":mode}))
    }

    /// Opens the first desktop target in background mode and returns its session id.
    pub fn open_session(&mut self) -> String {
        let target = self.first_target();
        let opened = self.open_desktop(&target, "background_semantic");
        opened["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("open failed: {opened}"))
            .to_owned()
    }

    pub fn observe(&mut self, session: &str) -> Value {
        self.call("adl_observe", json!({"session_id":session}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.finish() != Some(true) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn element<'a>(observation: &'a Value, name: &str) -> &'a Value {
    observation["elements"]
        .as_array()
        .unwrap_or_else(|| panic!("no elements: {observation}"))
        .iter()
        .find(|element| element["name"] == name)
        .unwrap_or_else(|| panic!("no element named {name}: {observation}"))
}

pub fn error_code(reply: &Value) -> &str {
    reply["error"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {reply}"))
}

pub const BROKER_TOKEN: &str = "TTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTTT";
pub const BROKER_EPOCH: &str = "11111111-1111-4111-8111-111111111111";

/// The host approval broker, reduced to the three calls the engine makes:
/// create (POST), poll (GET) and consume (DELETE).
pub struct Broker {
    pub origin: String,
    pub state: Arc<Mutex<BrokerState>>,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
pub struct BrokerState {
    /// `pending`, `approved`, `denied`, `expired` or `consumed`.
    pub decision: String,
    /// Decision applied automatically when a request is created.
    pub immediate: Option<String>,
    pub requests: Vec<Value>,
    pub consumed: usize,
    entry: Value,
}

impl Broker {
    pub fn start() -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        socket.set_nonblocking(true).unwrap();
        let state = Arc::new(Mutex::new(BrokerState {
            decision: "pending".into(),
            ..BrokerState::default()
        }));
        let stopped = Arc::new(AtomicBool::new(false));
        let (shared, stop) = (Arc::clone(&state), Arc::clone(&stopped));
        let authorization = format!(
            "authorization: bearer {}",
            BROKER_TOKEN.to_ascii_lowercase()
        );
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = socket.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut headers = String::new();
                let mut reader = BufReader::new(&stream);
                loop {
                    let before = headers.len();
                    if reader.read_line(&mut headers).unwrap_or_default() == 0
                        || &headers[before..] == "\r\n"
                    {
                        break;
                    }
                }
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                assert!(headers.to_ascii_lowercase().contains(&authorization));
                let request = headers.lines().next().unwrap().to_owned();
                let reply = {
                    let mut state = shared.lock().unwrap();
                    if request.starts_with("POST /v1/requests ") {
                        let entry: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(entry["control_epoch"], BROKER_EPOCH);
                        state.requests.push(entry["summary"].clone());
                        state.entry = entry;
                        state.decision =
                            state.immediate.clone().unwrap_or_else(|| "pending".into());
                    }
                    let consume = request.starts_with("DELETE ") && state.decision == "approved";
                    if consume {
                        state.decision = "consumed".into();
                        state.consumed += 1;
                    }
                    json!({"v":1,"request_id":state.entry["request_id"],
                        "binding":state.entry["binding"],"expires_at":state.entry["expires_at"],
                        "status":state.decision,"consumed_now":consume})
                    .to_string()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        Self {
            origin,
            state,
            stopped,
            worker: Some(worker),
        }
    }

    pub fn decide(&self, decision: &str) {
        self.state.lock().unwrap().decision = decision.into();
    }

    pub fn approve_on_create(&self) {
        self.state.lock().unwrap().immediate = Some("approved".into());
    }

    pub fn summaries(&self) -> Vec<Value> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn consumed(&self) -> usize {
        self.state.lock().unwrap().consumed
    }

    /// Environment that points the engine at this broker.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("ADL_APPROVAL_URL", self.origin.clone()),
            ("ADL_APPROVAL_TOKEN", BROKER_TOKEN.to_owned()),
            ("ADL_APPROVAL_EPOCH", BROKER_EPOCH.to_owned()),
        ]
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
