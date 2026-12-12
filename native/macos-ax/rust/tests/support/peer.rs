//! Shared driver for the macOS manual smokes: a child process spoken to in JSON lines.
//! The helper, the synthetic ADLFixture app and the read-only monitors all use this framing.
#![allow(dead_code)]

use serde_json::{json, Map, Value};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

/// `native/macos-ax`, where `./build.sh` leaves `build/`.
pub fn macos_ax_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

pub fn build_path(name: &str) -> PathBuf {
    macos_ax_root().join("build").join(name)
}

pub fn fixture_executable() -> PathBuf {
    build_path("ADLFixture.app/Contents/MacOS/ADLFixture")
}

pub fn helper_executable() -> PathBuf {
    build_path("adl-macos-ax-helper")
}

pub fn pause(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

pub fn request_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("smoke-{nanos:x}-{}", COUNTER.fetch_add(1, Ordering::SeqCst))
}

/// JavaScript truthiness for JSON values, as the original `assert(value)` calls used it.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

pub fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

/// `{op, request_id, ...extra}` as the helper expects it.
pub fn request(op: &str, extra: Value) -> Value {
    let mut map = Map::new();
    map.insert("op".into(), json!(op));
    map.insert("request_id".into(), json!(request_id()));
    if let Value::Object(extra) = extra {
        map.extend(extra);
    }
    Value::Object(map)
}

/// Merge two JSON objects (the second wins), like `{...a, ...b}`.
pub fn merged(base: &Value, extra: Value) -> Value {
    let mut map = base.as_object().cloned().unwrap_or_default();
    if let Value::Object(extra) = extra {
        map.extend(extra);
    }
    Value::Object(map)
}

#[derive(Clone, Copy)]
pub enum Stderr {
    Discard,
    Inherit,
}

pub struct Peer {
    pub child: Child,
    input: Option<ChildStdin>,
    lines: Receiver<Value>,
    timeout: Duration,
}

impl Peer {
    pub fn spawn<S: AsRef<OsStr>>(path: &Path, args: &[S], timeout: Duration, stderr: Stderr) -> Peer {
        let mut child = Command::new(path)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(match stderr {
                Stderr::Discard => Stdio::null(),
                Stderr::Inherit => Stdio::inherit(),
            })
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {} (run ./build.sh first): {e}", path.display()));
        let input = child.stdin.take();
        let output = child.stdout.take().expect("piped output");
        let (sender, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let Ok(line) = line else { break };
                let Ok(value) = serde_json::from_str::<Value>(&line) else { break };
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        Peer { child, input, lines, timeout }
    }

    /// The next JSON line, or `None` after a timeout or when the process has closed its output.
    pub fn try_next(&mut self) -> Option<Value> {
        match self.lines.recv_timeout(self.timeout) {
            Ok(value) => Some(value),
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        }
    }

    pub fn next(&mut self) -> Value {
        match self.lines.recv_timeout(self.timeout) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout) => panic!("response timed out after {:?}", self.timeout),
            Err(RecvTimeoutError::Disconnected) => panic!("process exited"),
        }
    }

    pub fn write(&mut self, value: &Value) {
        let mut line = serde_json::to_vec(value).expect("serializable");
        line.push(b'\n');
        if let Some(input) = self.input.as_mut() {
            let _ = input.write_all(&line).and_then(|()| input.flush());
        }
    }

    pub fn send(&mut self, value: &Value) -> Value {
        self.write(value);
        self.next()
    }

    pub fn call(&mut self, op: &str, extra: Value) -> Value {
        self.send(&request(op, extra))
    }

    /// Close stdin (EOF), the way `child.stdin.end()` did.
    pub fn close_input(&mut self) {
        self.input.take();
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// Wait for the process to exit (after `kill` or EOF).
    pub fn wait_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return true;
            }
            pause(10);
        }
        false
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Run the helper's fixed `--release-input` fallback; returns (exit code, parsed stdout).
pub fn release_input(helper: &Path) -> (i32, Value) {
    let mut child = Command::new(helper)
        .arg("--release-input")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("helper starts");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            _ if Instant::now() >= deadline => {
                let _ = child.kill();
                break;
            }
            _ => pause(10),
        }
    }
    let output = child.wait_with_output().expect("helper output");
    let parsed = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    (output.status.code().unwrap_or(-1), parsed)
}

/// Pass/fail bookkeeping with the original `PASS <label>` lines.
#[derive(Default)]
pub struct Checks {
    count: usize,
}

impl Checks {
    pub fn pass(&mut self, label: &str) {
        self.count += 1;
        println!("PASS {label}");
    }
    pub fn count(&self) -> usize {
        self.count
    }
}

pub fn success(response: &Value) {
    assert_eq!(response["ok"], true, "{response}");
}

pub fn refused(response: &Value, codes: &[&str]) {
    assert_eq!(response["ok"], false, "{response}");
    if !codes.is_empty() {
        let code = response["error"]["code"].as_str().unwrap_or("");
        assert!(codes.contains(&code), "{response}");
    }
}

pub fn assert_true(value: &Value, message: &str) {
    assert!(truthy(value), "{message}");
}

/// Standalone base64 decoder (the capture smoke inspects the PNG header and size).
pub fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut accumulator, mut bits) = (0u32, 0u32);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => panic!("invalid base64 byte {byte}"),
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((accumulator >> bits) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    out
}
