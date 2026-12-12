//! Minimal MCP-over-stdio client shared by the live-site and desktop acceptance tests.
//! Copied (not moved) from tests/stdio.rs so that file stays untouched.
#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, channel},
    thread,
    time::{Duration, Instant},
};

pub struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
    pub rpc_timeout: Duration,
}

impl Client {
    /// Starts the Rust server with `args`, an optional browser executable and extra environment.
    pub fn launch(args: &[&OsStr], directory: &Path, browser: Option<&OsStr>, env: &[(&str, &str)]) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .current_dir(directory)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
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
        ] {
            command.env_remove(key);
        }
        if let Some(browser) = browser {
            command.env("ADL_BROWSER_EXECUTABLE", browser);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn the native agentdesklink binary");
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
        Self { child, input, output, next: 0, rpc_timeout: Duration::from_secs(60) }
    }

    pub fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        let response = self.output.recv_timeout(self.rpc_timeout).expect("native MCP reply");
        assert_eq!(response["id"], id);
        response
    }

    pub fn initialize(&mut self) {
        let init = self.rpc("initialize", json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"adl-acceptance","version":"1"},"capabilities":{}}));
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    }

    /// Calls a tool and returns the parsed JSON text block.
    pub fn call(&mut self, name: &str, args: Value) -> Value {
        self.call_raw(name, args).0
    }

    /// Returns the parsed first text block plus all content blocks (images included).
    pub fn call_raw(&mut self, name: &str, args: Value) -> (Value, Vec<Value>) {
        let wire = self.rpc("tools/call", json!({"name": name, "arguments":args}));
        let blocks = wire["result"]["content"].as_array().expect("tool content").clone();
        let text = blocks.iter().find(|b| b["type"] == "text").expect("text block")["text"].as_str().unwrap();
        (serde_json::from_str(text).unwrap(), blocks)
    }

    /// Calls a tool and requires `ok: true`.
    pub fn ok(&mut self, name: &str, args: Value) -> Value {
        let data = self.call(name, args.clone());
        assert_eq!(data["ok"], true, "{name} {args} -> {data}");
        data
    }

    fn await_exit(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.input.take();
        if !self.await_exit() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Observes every page of a revision and returns the last page with all elements merged.
pub fn observe_all(client: &mut Client, session: &Value) -> Value {
    let mut page = client.ok("adl_observe", json!({"session_id":session,"token_budget":8000}));
    let revision = page["revision"].clone();
    let mut elements = page["elements"].as_array().cloned().unwrap_or_default();
    let mut pages = 1;
    while !page["next_cursor"].is_null() && pages < 20 {
        pages += 1;
        page = client.ok("adl_observe", json!({"session_id":session,"token_budget":8000,"cursor":page["next_cursor"]}));
        assert_eq!(page["revision"], revision);
        elements.extend(page["elements"].as_array().cloned().unwrap_or_default());
    }
    assert!(page["next_cursor"].is_null(), "observation did not finish in 20 pages");
    page["elements"] = Value::Array(elements);
    page
}

pub fn chromium() -> Option<PathBuf> {
    std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").map(PathBuf::from)
}

/// A child process speaking one JSON object per line (synthetic fixtures, helper, monitor).
pub struct Channel {
    pub child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
}

impl Channel {
    pub fn spawn(executable: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(executable)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn {}: {error}", executable.display()));
        let input = child.stdin.take();
        let stream = child.stdout.take().unwrap();
        let (sender, output) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if sender.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        Self { child, input, output }
    }

    pub fn next(&self) -> Value {
        self.output.recv_timeout(Duration::from_secs(10)).expect("fixture line within 10 s")
    }

    pub fn send(&mut self, value: Value) {
        writeln!(self.input.as_mut().expect("stdin open"), "{value}").unwrap();
    }

    pub fn call(&mut self, value: Value) -> Value {
        self.send(value);
        self.next()
    }

    /// Closes stdin (the old scripts' `p.stdin.end()`), which makes the monitor print its summary.
    pub fn close_stdin(&mut self) {
        self.input.take();
    }

    /// Asks the fixture to quit, then kills it if it does not exit within a second.
    pub fn quit(mut self) {
        if let Some(input) = self.input.as_mut() {
            let _ = writeln!(input, "{{\"op\":\"quit\"}}");
        }
        self.input.take();
        let until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < until {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Polls `adl_task` until the task leaves queued/running.
pub fn await_task(client: &mut Client, task: &Value, attempts: u32, pause_ms: u64) -> Value {
    let mut state = Value::Null;
    for _ in 0..attempts {
        state = client.ok("adl_task", json!({"task_id":task}));
        if !matches!(state["status"].as_str(), Some("queued" | "running")) {
            break;
        }
        thread::sleep(Duration::from_millis(pause_ms));
    }
    state
}

pub fn find<'a>(page: &'a Value, name: &str) -> &'a Value {
    page["elements"].as_array().unwrap().iter().find(|e| e["name"] == name).unwrap_or_else(|| {
        panic!(
            "missing {name}; {:?}",
            page["elements"].as_array().unwrap().iter().map(|e| (&e["role"], &e["name"])).collect::<Vec<_>>()
        )
    })
}

/// Decodes a PNG into (width, height, channels, bytes).
pub fn decode_png(bytes: &[u8]) -> (u32, u32, usize, Vec<u8>) {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().expect("PNG decodes");
    let mut buffer = vec![0; reader.output_buffer_size().expect("PNG size")];
    let info = reader.next_frame(&mut buffer).expect("PNG frame");
    let channels = info.color_type.samples();
    buffer.truncate(info.buffer_size());
    (info.width, info.height, channels, buffer)
}

pub fn assert_pixel_black(bytes: &[u8], x: u32, y: u32) {
    let (width, _, channels, data) = decode_png(bytes);
    let offset = (y as usize * width as usize + x as usize) * channels;
    assert_eq!(&data[offset..offset + 3], &[0, 0, 0], "pixel ({x},{y}) is masked black");
}

pub fn image_bytes(block: &Value) -> Vec<u8> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    STANDARD.decode(block["data"].as_str().expect("image data")).unwrap()
}

/// Environment variable naming a fixture path.
pub fn env_path(name: &str) -> PathBuf {
    std::env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {name} (see the header of tests/desktop_acceptance.rs)"))
}
