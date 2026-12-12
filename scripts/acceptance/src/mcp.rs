//! Minimal stdio MCP client (newline-delimited JSON-RPC) for the Rust server.
//! Requests may be in flight concurrently; replies are matched by id.

use crate::actor::{Signal, StageError, ToolClient};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub const PROTOCOL_VERSION: &str = "2025-11-25";
const MAX_FRAME: usize = 16 * 1024 * 1024;

type Pending = Arc<Mutex<HashMap<u64, Sender<Value>>>>;

pub struct McpClient {
    child: Mutex<Child>,
    input: Mutex<Option<ChildStdin>>,
    pending: Pending,
    next_id: Mutex<u64>,
    pub pid: u32,
}

fn io_error(error: impl std::fmt::Display) -> StageError {
    StageError::new("E_PROTOCOL", error.to_string())
}

impl McpClient {
    /// Start `server --config <config>` with the caller's environment (minus `ADL_*`) and `cwd`.
    pub fn start(server: &Path, config: &Path, cwd: &Path) -> Result<Self, StageError> {
        let mut command = Command::new(server);
        command
            .arg("--config")
            .arg(config)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let inherited: Vec<(OsString, OsString)> = std::env::vars_os()
            .filter(|(key, _)| !key.to_string_lossy().starts_with("ADL_"))
            .collect();
        command.env_clear().envs(inherited);
        let mut child = command.spawn().map_err(|e| StageError::new("E_SPAWN_FAILED", e.to_string()))?;
        let input = child.stdin.take();
        let output = child.stdout.take().expect("piped output");
        let mut stderr = child.stderr.take().expect("piped stderr");
        thread::spawn(move || {
            let mut sink = [0u8; 4096];
            while stderr.read(&mut sink).is_ok_and(|n| n > 0) {}
        });
        let pending: Pending = Arc::default();
        let dispatch = Arc::clone(&pending);
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.by_ref().take(MAX_FRAME as u64 + 1).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if line.len() > MAX_FRAME {
                    break;
                }
                let Ok(frame) = serde_json::from_slice::<Value>(&line) else { continue };
                if let Some(id) = frame["id"].as_u64() {
                    if frame.get("method").is_none() {
                        if let Some(sender) = dispatch.lock().expect("pending lock").remove(&id) {
                            let _ = sender.send(frame);
                        }
                    }
                }
            }
            // The server closed its output: wake every waiter.
            dispatch.lock().expect("pending lock").clear();
        });
        let pid = child.id();
        Ok(Self { child: Mutex::new(child), input: Mutex::new(input), pending, next_id: Mutex::new(0), pid })
    }

    fn send(&self, message: &Value) -> Result<(), StageError> {
        let mut packet = serde_json::to_vec(message).map_err(io_error)?;
        packet.push(b'\n');
        let mut input = self.input.lock().expect("input lock");
        let stdin = input.as_mut().ok_or_else(|| io_error("server input is closed"))?;
        stdin.write_all(&packet).and_then(|()| stdin.flush()).map_err(io_error)
    }

    fn register(&self) -> (u64, Receiver<Value>) {
        let mut next = self.next_id.lock().expect("id lock");
        *next += 1;
        let (sender, receiver) = channel();
        self.pending.lock().expect("pending lock").insert(*next, sender);
        (*next, receiver)
    }

    /// Send a request and wait for its reply, a deadline, or cancellation.
    pub fn request(&self, method: &str, params: Value, timeout: Duration, signal: &Signal) -> Result<Value, StageError> {
        let (id, receiver) = self.register();
        let outcome = (|| {
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
            let deadline = Instant::now() + timeout;
            loop {
                if signal.aborted() {
                    let _ = self.send(&json!({
                        "jsonrpc": "2.0", "method": "notifications/cancelled",
                        "params": {"requestId": id, "reason": "cancelled"}
                    }));
                    return Err(StageError::cancelled());
                }
                if Instant::now() >= deadline {
                    let _ = self.send(&json!({
                        "jsonrpc": "2.0", "method": "notifications/cancelled",
                        "params": {"requestId": id, "reason": "timeout"}
                    }));
                    return Err(StageError::new("E_TIMEOUT", format!("{method} timed out")));
                }
                match receiver.recv_timeout(Duration::from_millis(10)) {
                    Ok(frame) => {
                        if let Some(error) = frame.get("error") {
                            return Err(StageError::new(
                                "E_MCP_ERROR",
                                error["message"].as_str().unwrap_or("MCP error").to_owned(),
                            ));
                        }
                        return frame.get("result").cloned().ok_or_else(|| io_error("reply without result"));
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Err(io_error("server closed its output")),
                }
            }
        })();
        self.pending.lock().expect("pending lock").remove(&id);
        outcome
    }

    pub fn initialize(&self) -> Result<Value, StageError> {
        let signal = Signal::new();
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientInfo": {"name": "business-acceptance", "version": "1"},
                "capabilities": {},
            }),
            Duration::from_secs(60),
            &signal,
        )?;
        if !result["capabilities"].is_object() {
            return Err(io_error("initialize returned no capabilities"));
        }
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(result)
    }

    pub fn list_tools(&self) -> Result<Value, StageError> {
        self.request("tools/list", json!({}), Duration::from_secs(30), &Signal::new())
    }

    /// Direct children of the server process (the macOS helper); empty when `pgrep` is missing.
    pub fn child_pids(&self) -> Vec<u64> {
        Command::new("/usr/bin/pgrep")
            .args(["-P", &self.pid.to_string()])
            .output()
            .map(|out| {
                String::from_utf8_lossy(&out.stdout).split_whitespace().filter_map(|p| p.parse().ok()).collect()
            })
            .unwrap_or_default()
    }

    pub fn close(&self) {
        self.input.lock().expect("input lock").take();
        let mut child = self.child.lock().expect("child lock");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl ToolClient for McpClient {
    fn call_tool(&self, name: &str, arguments: &Value, timeout: Duration, signal: &Signal) -> Result<Value, StageError> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}), timeout, signal)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        self.close();
    }
}
