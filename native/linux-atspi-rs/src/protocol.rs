use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

pub const MAX_LINE: usize = 65_536;
pub const MAX_TEXT: usize = 512;
const MAX_FILL_BYTES: usize = 4_096;
const ACTION_NAMES: &[&str] = &["click", "fill", "check", "select", "scroll"];

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
    pub may_have_executed: bool,
}

impl Error {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            may_have_executed: false,
        }
    }

    pub fn after_dispatch(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            may_have_executed: true,
            ..Self::new(code, message)
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new("E_BAD_REQUEST", message)
    }
}

pub enum Command {
    ReleaseInput,
    Serve {
        app_id: String,
        app_path: PathBuf,
        all_apps: bool,
        policy: Policy,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Standard,
    Ask,
}

pub struct Control {
    pub role: String,
    pub allowed: Vec<String>,
}

pub struct Policy {
    pub allow_all: bool,
    pub controls: Option<HashMap<String, Control>>,
    pub mode: Option<Mode>,
}

impl Policy {
    pub fn active(&self) -> bool {
        self.allow_all || self.controls.is_some() || self.mode.is_some()
    }
}

pub fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> std::result::Result<Command, String> {
    let mut args = args.into_iter();
    let mut app_id = None;
    let mut app_path = None;
    let mut all_apps = false;
    let mut allow_all = false;
    let mut controls = None;
    let mut mode = None;
    let mut release = false;
    while let Some(arg) = args.next() {
        let flag = arg.to_string_lossy();
        match flag.as_ref() {
            "--release-input" => release = true,
            "--all-apps" => all_apps = true,
            "--allow-all" => allow_all = true,
            "--restrict-targets" | "--visual-enabled" | "--lifecycle-enabled" => {}
            "--app-id"
            | "--app-path"
            | "--controls-file"
            | "--operation-mode"
            | "--interactive-config" => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("missing value for {flag}"))?;
                match flag.as_ref() {
                    "--app-id" => app_id = value.into_string().ok(),
                    "--app-path" => app_path = Some(PathBuf::from(value)),
                    "--controls-file" => controls = Some(PathBuf::from(value)),
                    "--operation-mode" => {
                        mode = Some(match value.to_str() {
                            Some("standard") => Mode::Standard,
                            Some("ask") => Mode::Ask,
                            _ => {
                                return Err(format!(
                                    "unsupported --operation-mode {}",
                                    value.to_string_lossy()
                                ))
                            }
                        });
                    }
                    _ => {}
                }
            }
            _ => return Err(format!("unknown argument {flag}")),
        }
    }
    if release {
        return Ok(Command::ReleaseInput);
    }
    let missing = || "--app-id and an absolute --app-path are required".to_owned();
    let app_id = app_id
        .filter(|id| !id.is_empty() && id.chars().count() <= 128 && !id.contains('\0'))
        .ok_or_else(missing)?;
    let app_path = app_path
        .filter(|path| path.is_absolute())
        .ok_or_else(missing)?;
    let controls = controls.as_deref().map(load_controls).transpose()?;
    Ok(Command::Serve {
        app_id,
        app_path,
        all_apps,
        policy: Policy {
            allow_all,
            controls,
            mode,
        },
    })
}

fn load_controls(path: &Path) -> std::result::Result<HashMap<String, Control>, String> {
    let unreadable = |error: io::Error| format!("controls file unreadable: {}", error.kind());
    let file = File::open(path).map_err(unreadable)?;
    if file.metadata().map_err(unreadable)?.len() > MAX_LINE as u64 {
        return Err("controls file too large".to_owned());
    }
    let mut data = Vec::new();
    file.take((MAX_LINE + 1) as u64)
        .read_to_end(&mut data)
        .map_err(unreadable)?;
    if data.len() > MAX_LINE {
        return Err("controls file too large".to_owned());
    }
    let raw: Value = serde_json::from_slice(&data)
        .map_err(|_| "controls file unreadable: invalid JSON".to_owned())?;
    let object = raw
        .as_object()
        .filter(|entries| entries.len() <= 256)
        .ok_or_else(|| "controls file must be an object of at most 256 entries".to_owned())?;
    let mut controls = HashMap::new();
    for (id, raw) in object {
        let entry = raw.as_object().filter(|entry| {
            entry.len() == 2 && entry.contains_key("role") && entry.contains_key("allowed")
        });
        let Some(entry) = entry.filter(|_| !id.is_empty() && id.chars().count() <= 256) else {
            return Err(
                r#"controls entry must be {"role": <role>, "allowed": [actions]}"#.to_owned(),
            );
        };
        let invalid = || format!("controls entry for {id} is invalid");
        let role = entry["role"]
            .as_str()
            .filter(|role| !role.is_empty())
            .ok_or_else(invalid)?;
        let allowed = entry["allowed"]
            .as_array()
            .filter(|list| !list.is_empty() && list.len() <= 5)
            .ok_or_else(invalid)?;
        let allowed = allowed
            .iter()
            .map(|action| {
                action
                    .as_str()
                    .filter(|action| ACTION_NAMES.contains(action))
                    .map(str::to_owned)
                    .ok_or_else(invalid)
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        controls.insert(
            id.clone(),
            Control {
                role: role.trim().to_lowercase().replace('_', " "),
                allowed,
            },
        );
    }
    Ok(controls)
}

pub enum Request<'a> {
    Discover,
    Open { target: &'a str, mode: &'a str },
    Snapshot { target: &'a str, session: &'a str },
    Close { target: &'a str, session: &'a str },
    Act(Act<'a>),
}

pub struct Act<'a> {
    pub target: &'a str,
    pub session: &'a str,
    pub element: &'a str,
    pub revision: u64,
    pub action: Action<'a>,
    pub approved: bool,
}

pub enum Action<'a> {
    Click,
    Fill(&'a str),
    Check(bool),
    Select(Option<&'a str>),
    Scroll(Direction),
}

impl Action<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::Fill(_) => "fill",
            Self::Check(_) => "check",
            Self::Select(_) => "select",
            Self::Scroll(_) => "scroll",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
}

fn bounded_id(raw: &Value) -> Option<&str> {
    raw.as_str()
        .filter(|id| !id.is_empty() && id.chars().count() <= 128)
}

fn validate(request: &Map<String, Value>) -> Result<Request<'_>> {
    const OPEN: &[&str] = &["target_id", "mode"];
    const SESSION: &[&str] = &["target_id", "session_id"];
    const ACT: &[&str] = &[
        "target_id",
        "session_id",
        "element_id",
        "expected_revision",
        "action",
        "value",
        "checked",
        "direction",
        "approved",
    ];
    let op = request
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fields = match op {
        "discover" => &[],
        "open" => OPEN,
        "snapshot" | "close" => SESSION,
        "act" => ACT,
        _ => return Err(Error::new("E_UNSUPPORTED_ACTION", "unsupported operation")),
    };
    if request
        .keys()
        .any(|key| key != "op" && key != "request_id" && !fields.contains(&key.as_str()))
    {
        return Err(Error::bad_request("unknown request fields"));
    }
    for key in [
        "target_id",
        "session_id",
        "element_id",
        "mode",
        "action",
        "direction",
    ] {
        if request
            .get(key)
            .is_some_and(|value| bounded_id(value).is_none())
        {
            return Err(Error::bad_request(format!("invalid {key}")));
        }
    }
    if op == "discover" {
        return Ok(Request::Discover);
    }
    let string = |key| request.get(key).and_then(Value::as_str);
    let target = string("target_id").ok_or_else(|| Error::bad_request("target_id required"))?;
    if op == "open" {
        let mode = string("mode").ok_or_else(|| Error::bad_request("mode required"))?;
        return Ok(Request::Open { target, mode });
    }
    let session = string("session_id").ok_or_else(|| Error::bad_request("session_id required"))?;
    if op == "snapshot" {
        return Ok(Request::Snapshot { target, session });
    }
    if op == "close" {
        return Ok(Request::Close { target, session });
    }
    let (Some(element), Some(action), Some(revision)) = (
        string("element_id"),
        string("action"),
        request.get("expected_revision").and_then(Value::as_u64),
    ) else {
        return Err(Error::bad_request(
            "act needs element_id, action and expected_revision",
        ));
    };
    let (action, argument) = match action {
        "click" => (Action::Click, None),
        "fill" => {
            let value = string("value")
                .filter(|value| {
                    value.len() <= MAX_FILL_BYTES
                        && !value
                            .bytes()
                            .any(|byte| matches!(byte, 0..=8 | 11..=12 | 14..=31 | 127))
                })
                .ok_or_else(|| Error::bad_request("fill needs a bounded plain-text value"))?;
            (Action::Fill(value), Some("value"))
        }
        "select" => {
            let value = request
                .get("value")
                .map(|raw| {
                    raw.as_str()
                        .filter(|value| !value.trim().is_empty() && value.len() <= MAX_TEXT)
                        .ok_or_else(|| Error::bad_request("select needs a non-empty option value"))
                })
                .transpose()?;
            (Action::Select(value), Some("value"))
        }
        "check" => {
            let checked = request
                .get("checked")
                .and_then(Value::as_bool)
                .ok_or_else(|| Error::bad_request("check needs a boolean checked"))?;
            (Action::Check(checked), Some("checked"))
        }
        "scroll" => {
            let direction = match string("direction") {
                Some("up") => Direction::Up,
                Some("down") => Direction::Down,
                _ => return Err(Error::bad_request("scroll needs direction up or down")),
            };
            (Action::Scroll(direction), Some("direction"))
        }
        _ => return Err(Error::new("E_UNSUPPORTED_ACTION", "unsupported action")),
    };
    for field in ["value", "checked", "direction"] {
        if request.contains_key(field) && Some(field) != argument {
            return Err(Error::bad_request(format!(
                "{field} is not valid for {}",
                action.name()
            )));
        }
    }
    let approved = match request.get("approved") {
        None => false,
        Some(Value::Bool(true)) => true,
        _ => return Err(Error::bad_request("approved must be true when present")),
    };
    Ok(Request::Act(Act {
        target,
        session,
        element,
        revision,
        action,
        approved,
    }))
}

fn error_reply(id: &str, error: Error) -> Value {
    let message: String = error.message.chars().take(MAX_TEXT).collect();
    let mut reply =
        json!({"ok": false, "request_id": id, "error": {"code": error.code, "message": message}});
    if error.may_have_executed {
        reply["may_have_executed"] = Value::Bool(true);
    }
    reply
}

fn handle_line(
    line: &[u8],
    dispatch: &mut impl FnMut(Request<'_>) -> Result<Value>,
) -> Option<Value> {
    if line.iter().all(|byte| matches!(byte, b' ' | b'\t'..=b'\r')) {
        return None;
    }
    let raw = match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(object)) => object,
        Ok(_) => {
            return Some(error_reply(
                "",
                Error::bad_request("request must be an object"),
            ))
        }
        Err(_) => return Some(error_reply("", Error::bad_request("invalid JSON"))),
    };
    if raw.get("op").and_then(Value::as_str) == Some("cancel_input") {
        return None;
    }
    let Some(id) = raw.get("request_id").and_then(bounded_id) else {
        return Some(error_reply("", Error::bad_request("request_id required")));
    };
    Some(match validate(&raw).and_then(dispatch) {
        Ok(data) => json!({"ok": true, "request_id": id, "result": data}),
        Err(error) => error_reply(id, error),
    })
}

fn write_reply(out: &mut impl Write, reply: Value) -> io::Result<()> {
    let mut data = serde_json::to_vec(&reply)?;
    if data.len() >= MAX_LINE {
        data = serde_json::to_vec(&error_reply(
            reply["request_id"].as_str().unwrap_or_default(),
            Error::new("E_RESOURCE_LIMIT", "reply exceeds 64 KiB"),
        ))?;
    }
    out.write_all(&data)?;
    out.write_all(b"\n")?;
    out.flush()
}

pub fn serve(
    mut input: impl BufRead,
    mut out: impl Write,
    mut dispatch: impl FnMut(Request<'_>) -> Result<Value>,
) -> io::Result<u8> {
    let mut line = Vec::new();
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(0);
        }
        let newline = chunk.iter().position(|byte| *byte == b'\n');
        let count = newline.unwrap_or(chunk.len());
        if line.len() + count > MAX_LINE {
            write_reply(
                &mut out,
                error_reply("", Error::bad_request("request exceeds 64 KiB")),
            )?;
            return Ok(1);
        }
        line.extend_from_slice(&chunk[..count]);
        input.consume(count + usize::from(newline.is_some()));
        if newline.is_some() {
            if let Some(reply) = handle_line(&line, &mut dispatch) {
                write_reply(&mut out, reply)?;
            }
            line.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_is_silent_and_stream_dispatch_is_ordered_after_invalid_requests() {
        let input = b"{\"op\":\"cancel_input\"}\n{broken\n{\"op\":\"discover\",\"request_id\":\"one\"}\n{\"op\":\"discover\",\"request_id\":\"two\"}\n";
        let mut out = Vec::new();
        let mut dispatch_count = 0;
        assert_eq!(
            serve(input.as_slice(), &mut out, |request| {
                assert!(matches!(request, Request::Discover));
                dispatch_count += 1;
                Ok(json!(dispatch_count))
            })
            .unwrap(),
            0
        );
        let replies: Vec<Value> = out
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[0]["error"]["code"], "E_BAD_REQUEST");
        assert_eq!(
            replies[1],
            json!({"ok": true, "request_id": "one", "result": 1})
        );
        assert_eq!(
            replies[2],
            json!({"ok": true, "request_id": "two", "result": 2})
        );
    }

    #[test]
    fn line_cap_applies_even_if_newline_arrived_in_the_same_read() {
        let mut input = vec![b'a'; MAX_LINE + 1];
        input.push(b'\n');
        let mut out = Vec::new();
        assert_eq!(
            serve(input.as_slice(), &mut out, |_| panic!(
                "oversize request dispatched"
            ))
            .unwrap(),
            1
        );
        let reply: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(reply["error"]["code"], "E_BAD_REQUEST");
    }
}
