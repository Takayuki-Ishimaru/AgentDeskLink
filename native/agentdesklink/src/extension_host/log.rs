//! Logging to the VS Code output channel and the test-only wire trace.
//!
//! `Logger` is the replacement for `log.line` of `shared.ts`. `Trace` writes
//! one JSON line per message when `ADL_EXTENSION_HOST_TRACE=<file>` is set; it
//! records the shape of each message, never string contents, so tokens,
//! environment values, paths and page text cannot reach the file.

use super::host::{Level, VsCode};
use serde_json::{Map, Value, json};
use std::{
    env,
    fs::{File, OpenOptions},
    io::Write,
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

pub const TRACE_ENV: &str = "ADL_EXTENSION_HOST_TRACE";

#[derive(Clone)]
pub struct Logger {
    vscode: Arc<dyn VsCode>,
}

impl Logger {
    pub fn new(vscode: Arc<dyn VsCode>) -> Self {
        Self { vscode }
    }
    pub fn info(&self, text: impl AsRef<str>) {
        self.vscode.log(Level::Info, text.as_ref());
    }
    pub fn warn(&self, text: impl AsRef<str>) {
        self.vscode.log(Level::Warning, text.as_ref());
    }
    pub fn error(&self, text: impl AsRef<str>) {
        self.vscode.log(Level::Error, text.as_ref());
    }
}

/// String values under these keys are protocol vocabulary (method names,
/// causes, setting keys, button ids) and are kept when short.
const PLAIN_KEYS: [&str; 14] = [
    "id", "cause", "action", "level", "code", "target", "scope", "type", "key", "keys", "op",
    "state", "platform", "arch",
];
const PLAIN_LIMIT: usize = 64;
const ARRAY_LIMIT: usize = 16;
const DEPTH_LIMIT: usize = 8;

fn secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "env" || key.contains("token") || key.contains("secret") || key.contains("password")
}

/// Replaces every string by its length, except protocol vocabulary, and whole
/// subtrees under secret-looking keys by a marker. Numbers, booleans, object
/// keys and array lengths are kept, which is what the VS Code harness needs
/// (for example the number of MCP definitions).
pub fn redact(value: &Value) -> Value {
    redact_at(value, false, 0)
}

fn redact_at(value: &Value, plain: bool, depth: usize) -> Value {
    if depth > DEPTH_LIMIT {
        return Value::String("<nested>".into());
    }
    match value {
        Value::String(text) if plain && text.len() <= PLAIN_LIMIT => value.clone(),
        Value::String(text) => Value::String(format!("<string:{}>", text.len())),
        Value::Array(items) => {
            let mut output: Vec<_> = items
                .iter()
                .take(ARRAY_LIMIT)
                .map(|item| redact_at(item, plain, depth + 1))
                .collect();
            if items.len() > ARRAY_LIMIT {
                output.push(Value::String(format!("<+{}>", items.len() - ARRAY_LIMIT)));
            }
            Value::Array(output)
        }
        Value::Object(members) => Value::Object(
            members
                .iter()
                .map(|(key, member)| {
                    let member = if secret_key(key) {
                        Value::String("<redacted>".into())
                    } else {
                        redact_at(member, PLAIN_KEYS.contains(&key.as_str()), depth + 1)
                    };
                    (key.clone(), member)
                })
                .collect::<Map<_, _>>(),
        ),
        other => other.clone(),
    }
}

/// Direction of a traced message, from the sidecar's point of view.
#[derive(Clone, Copy)]
pub enum Direction {
    Received,
    Sent,
}

pub struct Trace {
    file: Option<Mutex<File>>,
    started: Instant,
}

impl Trace {
    #[cfg(test)]
    pub fn disabled() -> Self {
        Self {
            file: None,
            started: Instant::now(),
        }
    }

    /// Opens the file named by `ADL_EXTENSION_HOST_TRACE` for appending. A
    /// file that cannot be opened disables tracing; it never stops the sidecar.
    pub fn from_env() -> Self {
        let file = env::var_os(TRACE_ENV)
            .filter(|path| !path.is_empty())
            .and_then(|path| OpenOptions::new().create(true).append(true).open(path).ok());
        Self {
            file: file.map(Mutex::new),
            started: Instant::now(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.file.is_some()
    }

    fn write(&self, direction: Direction, mut entry: Map<String, Value>) {
        let Some(file) = &self.file else { return };
        entry.insert(
            "ms".into(),
            u64::try_from(self.started.elapsed().as_millis())
                .unwrap_or(u64::MAX)
                .into(),
        );
        entry.insert(
            "dir".into(),
            match direction {
                Direction::Received => "recv",
                Direction::Sent => "send",
            }
            .into(),
        );
        let mut line = Value::Object(entry).to_string();
        line.push('\n');
        let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = file.write_all(line.as_bytes());
    }

    pub fn request(&self, direction: Direction, id: u64, method: &str, params: &Value) {
        if !self.enabled() {
            return;
        }
        let Value::Object(entry) = json!({
            "type": "request", "id": id, "method": method, "params": redact(params),
        }) else {
            return;
        };
        self.write(direction, entry);
    }

    pub fn notification(&self, direction: Direction, method: &str, params: &Value) {
        if !self.enabled() {
            return;
        }
        let Value::Object(entry) = json!({
            "type": "notification", "method": method, "params": redact(params),
        }) else {
            return;
        };
        self.write(direction, entry);
    }

    /// `method` is the method of the request this answers, when known.
    pub fn response(
        &self,
        direction: Direction,
        id: u64,
        method: Option<&str>,
        result: &Result<Value, super::wire::RpcError>,
    ) {
        if !self.enabled() {
            return;
        }
        let mut entry = Map::new();
        entry.insert("type".into(), "response".into());
        entry.insert("id".into(), id.into());
        if let Some(method) = method {
            entry.insert("method".into(), method.into());
        }
        match result {
            Ok(value) => entry.insert("result".into(), redact(value)),
            // Only the code: messages are user-facing text.
            Err(error) => entry.insert("error".into(), json!({"code": error.code})),
        };
        self.write(direction, entry);
    }

    /// A line about the connection itself (start, end, failure).
    pub fn event(&self, name: &str, detail: &str) {
        if !self.enabled() {
            return;
        }
        let mut entry = Map::new();
        entry.insert("type".into(), "event".into());
        entry.insert("event".into(), name.into());
        entry.insert("detail".into(), detail.into());
        self.write(Direction::Sent, entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_keeps_shape_and_vocabulary_but_no_content() {
        let value = json!({
            "seq": 4,
            "cause": "config",
            "keys": ["browserOrigins"],
            "definitions": [{
                "label": "AgentDeskLink",
                "command": "/opt/adl/agentdesklink",
                "args": ["--config", "/home/u/secret-project/config.json"],
                "env": {"ADL_APPROVAL_TOKEN": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"},
                "approvalToken": "BBBB",
            }],
            "id": "x".repeat(65),
            "trusted": true,
        });
        let redacted = redact(&value);
        let text = redacted.to_string();
        assert!(!text.contains("AAAA") && !text.contains("BBBB"));
        assert!(!text.contains("secret-project") && !text.contains("/opt/adl"));
        assert_eq!(redacted["seq"], 4);
        assert_eq!(redacted["cause"], "config");
        assert_eq!(redacted["keys"], json!(["browserOrigins"]));
        assert_eq!(redacted["trusted"], true);
        assert_eq!(redacted["definitions"].as_array().unwrap().len(), 1);
        assert_eq!(redacted["definitions"][0]["env"], "<redacted>");
        assert_eq!(redacted["definitions"][0]["approvalToken"], "<redacted>");
        assert_eq!(redacted["definitions"][0]["label"], "<string:13>");
        assert_eq!(redacted["id"], "<string:65>");
    }

    #[test]
    fn long_arrays_and_deep_values_are_bounded() {
        let array = redact(&json!((0..40).collect::<Vec<_>>()));
        assert_eq!(array.as_array().unwrap().len(), ARRAY_LIMIT + 1);
        assert_eq!(array[ARRAY_LIMIT], "<+24>");
        let mut deep = json!("leaf");
        for _ in 0..20 {
            deep = json!({"a": deep});
        }
        assert!(redact(&deep).to_string().contains("<nested>"));
    }
}
