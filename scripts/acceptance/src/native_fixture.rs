//! Owned macOS fixtures driven over JSON lines: the dummy business app and the read-only
//! input/focus observer. Both are test-only Swift programs built by `adl-acceptance build-macos`.

use crate::{
    actor::{StageContext, StageError},
    model::SharedApp,
    scenarios::Scenario,
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub const DESKTOP_APPLICATION_ID: &str = "local.agentdesklink.business";

pub fn native_executable(root: &Path) -> PathBuf {
    root.join("native/macos-ax/build/ADLBusiness.app/Contents/MacOS/ADLBusiness")
}
pub fn helper_executable(root: &Path) -> PathBuf {
    root.join("native/macos-ax/build/adl-macos-ax-helper")
}
pub fn observer_executable(root: &Path) -> PathBuf {
    root.join("native/macos-ax/build/adl-concurrency-monitor")
}

type Pending = Arc<Mutex<HashMap<u64, Sender<Value>>>>;
type EventHandler = Arc<Mutex<Option<Box<dyn FnMut(&Value) + Send>>>>;

pub struct JsonProcess {
    child: Mutex<Child>,
    input: Mutex<Option<ChildStdin>>,
    pending: Pending,
    sequence: AtomicU64,
    handler: EventHandler,
    ready: Mutex<Receiver<Value>>,
}

fn failure(message: impl Into<String>) -> StageError {
    StageError::internal(message)
}

impl JsonProcess {
    pub fn start(executable: &Path) -> Result<Self, StageError> {
        let mut child = Command::new(executable)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| failure(format!("cannot start {}: {e}", executable.display())))?;
        let input = child.stdin.take();
        let output = child.stdout.take().expect("piped output");
        let mut stderr = child.stderr.take().expect("piped stderr");
        thread::spawn(move || {
            let mut sink = [0u8; 2048];
            while stderr.read(&mut sink).is_ok_and(|n| n > 0) {}
        });
        let pending: Pending = Arc::default();
        let handler: EventHandler = Arc::default();
        let (ready_tx, ready_rx) = channel();
        let (dispatch, events) = (Arc::clone(&pending), Arc::clone(&handler));
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                let Ok(value) = serde_json::from_str::<Value>(&line) else { break };
                if value["event"] == "ready" {
                    let _ = ready_tx.send(value);
                } else if let Some(id) = value["reply_to"].as_u64() {
                    if let Some(sender) = dispatch.lock().expect("pending lock").remove(&id) {
                        let _ = sender.send(value);
                    }
                } else if let Some(handle) = events.lock().expect("handler lock").as_mut() {
                    handle(&value);
                }
            }
            dispatch.lock().expect("pending lock").clear();
        });
        Ok(Self {
            child: Mutex::new(child),
            input: Mutex::new(input),
            pending,
            sequence: AtomicU64::new(0),
            handler,
            ready: Mutex::new(ready_rx),
        })
    }

    pub fn set_handler(&self, handler: impl FnMut(&Value) + Send + 'static) {
        *self.handler.lock().expect("handler lock") = Some(Box::new(handler));
    }

    pub fn wait_ready(&self, timeout: Duration) -> Result<Value, StageError> {
        self.ready
            .lock()
            .expect("ready lock")
            .recv_timeout(timeout)
            .map_err(|e| match e {
                RecvTimeoutError::Timeout => failure("Owned fixture startup timeout"),
                RecvTimeoutError::Disconnected => failure("Owned fixture exited before it was ready"),
            })
    }

    fn write(&self, value: &Value) -> Result<(), StageError> {
        let mut line = serde_json::to_vec(value).map_err(|e| failure(e.to_string()))?;
        line.push(b'\n');
        let mut input = self.input.lock().expect("input lock");
        let stdin = input.as_mut().ok_or_else(|| failure("Owned fixture is closed"))?;
        stdin.write_all(&line).and_then(|()| stdin.flush()).map_err(|e| failure(e.to_string()))
    }

    /// Fire-and-forget command; the fixture's reply, if any, is dropped.
    pub fn send(&self, data: Value) -> Result<(), StageError> {
        let id = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let mut data = data;
        data["id"] = json!(id);
        self.write(&data)
    }

    pub fn request(&self, data: Value, timeout: Duration) -> Result<Value, StageError> {
        let id = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let op = data["op"].as_str().unwrap_or("?").to_owned();
        let mut data = data;
        data["id"] = json!(id);
        let (sender, receiver) = channel();
        self.pending.lock().expect("pending lock").insert(id, sender);
        let outcome = self.write(&data).and_then(|()| {
            receiver.recv_timeout(timeout).map_err(|e| match e {
                RecvTimeoutError::Timeout => failure(format!("Fixture command timed out: {op}")),
                RecvTimeoutError::Disconnected => failure("Owned fixture exited"),
            })
        });
        self.pending.lock().expect("pending lock").remove(&id);
        outcome
    }

    pub fn close(&self) {
        let _ = self.request(json!({"op": "quit"}), Duration::from_millis(500));
        self.input.lock().expect("input lock").take();
        let mut child = self.child.lock().expect("child lock");
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for JsonProcess {
    fn drop(&mut self) {
        self.close();
    }
}

fn start_checked(executable: &Path) -> Result<(JsonProcess, Value), StageError> {
    let process = JsonProcess::start(executable)?;
    let ready = process.wait_ready(Duration::from_secs(10))?;
    Ok((process, ready))
}

fn generation() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{nanos:x}-{:x}-{:x}", std::process::id(), COUNTER.fetch_add(1, Ordering::SeqCst))
}

pub struct NativeFixture {
    pub pid: u64,
    process: Arc<JsonProcess>,
    current: Arc<Mutex<String>>,
}

impl NativeFixture {
    pub fn start(executable: &Path, app: SharedApp) -> Result<Self, StageError> {
        let (process, ready) = start_checked(executable)?;
        if ready["application_id"] != DESKTOP_APPLICATION_ID {
            return Err(failure("Native fixture bundle identity mismatch"));
        }
        let process = Arc::new(process);
        let current = Arc::new(Mutex::new(String::new()));
        let (replier, generation_now) = (Arc::clone(&process), Arc::clone(&current));
        process.set_handler(move |event| {
            let generation = generation_now.lock().expect("generation lock").clone();
            if event["event"] != "apply" || event["generation"] != generation.as_str() {
                return;
            }
            let result = match (event["case_id"].as_str(), event["stage"].as_i64()) {
                (Some(case_id), Some(stage)) => {
                    app.lock().map(|mut a| a.execute(case_id, stage, &event["inputs"])).unwrap_or_else(
                        |_| json!({"error": "backend_failed"}),
                    )
                }
                _ => json!({"error": "backend_failed"}),
            };
            let _ = replier.send(json!({"op": "result", "generation": generation, "result": result}));
        });
        Ok(Self { pid: ready["pid"].as_u64().unwrap_or(0), process, current })
    }

    pub fn prepare(&self, scenario: &Scenario, index: usize) -> Result<(), StageError> {
        let stage = &scenario.stages[index];
        let generation = generation();
        *self.current.lock().expect("generation lock") = generation.clone();
        let fields: Vec<&String> = stage.inputs.keys().collect();
        self.process.request(
            json!({
                "op": "configure", "case_id": scenario.id, "stage": index,
                "generation": generation, "workflow": stage.workflow, "fields": fields,
            }),
            Duration::from_secs(5),
        )?;
        Ok(())
    }

    pub fn state(&self) -> Result<Value, StageError> {
        Ok(self.process.request(json!({"op": "state"}), Duration::from_secs(5))?["state"].clone())
    }

    pub fn close(&self) {
        self.process.close();
    }
}

pub struct Observer {
    pub ready: Value,
    process: JsonProcess,
}

impl Observer {
    pub fn start(executable: &Path) -> Result<Self, StageError> {
        let (process, ready) = start_checked(executable)?;
        if ready["accessibility"].as_bool() != Some(true) {
            return Err(failure("Read-only observer lacks Accessibility permission"));
        }
        Ok(Self { ready, process })
    }

    fn metrics(&self, data: Value) -> Result<Value, StageError> {
        Ok(self.process.request(data, Duration::from_secs(5))?["metrics"].clone())
    }

    pub fn begin(&self, label: &str, target_pid: u64, helper_pids: &[u64]) -> Result<Value, StageError> {
        self.metrics(json!({"op": "begin", "label": label, "target_pid": target_pid, "helper_pids": helper_pids}))
    }
    pub fn snapshot(&self) -> Result<Value, StageError> {
        self.metrics(json!({"op": "snapshot"}))
    }
    pub fn end(&self) -> Result<Value, StageError> {
        self.metrics(json!({"op": "end"}))
    }
    pub fn close(&self) {
        self.process.close();
    }
}

/// Context patch for a stage: the browser URL of the case page, and the desktop application ID.
pub fn stage_context(web_origin: &str, scenario: &Scenario, index: usize) -> StageContext {
    StageContext {
        browser_url: Some(format!("{web_origin}/case/{}/{index}", scenario.id)),
        desktop_application_id: Some(DESKTOP_APPLICATION_ID.to_owned()),
        signal: None,
    }
}

pub fn activity(before: &Value, after: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "key_down_events", "pointer_events", "click_events", "scroll_events", "foreground_transitions",
        "focus_transitions", "target_foreground_samples", "target_focus_samples", "ai_sourced_input_events",
        "probe_errors", "samples",
    ] {
        out.insert(key.into(), crate::num(after[key].as_f64().unwrap_or(0.0) - before[key].as_f64().unwrap_or(0.0)));
    }
    Value::Object(out)
}

pub fn total_events(metrics: &Value) -> f64 {
    ["key_down_events", "pointer_events", "click_events", "scroll_events"]
        .iter()
        .map(|k| metrics[*k].as_f64().unwrap_or(0.0))
        .sum()
}
