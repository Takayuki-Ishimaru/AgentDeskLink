//! Scriptable, cross-platform stand-in for the native desktop helpers
//! (Windows UIA, macOS AX, Linux AT-SPI). It speaks the same JSONL protocol
//! that `src/desktop.rs` uses and never touches the real desktop: it sends no
//! keyboard or mouse input, takes no focus and captures no screen. Its only
//! side effects are a JSONL log file and its own exit status.
//!
//! The behaviour is read from the JSON file named by `FAKE_DESKTOP_SCRIPT`.
//! The file is re-read before every request, so a test can change the script
//! between two MCP calls (for example to bump the native revision).
//!
//! Script keys (all optional):
//! - `log`: path of the JSONL log (launch, arrived, reply, cancel_input, eof).
//! - `target_id`, `label`, `target`: default window and overrides merged into it.
//! - `targets`: replaces the discovery target list completely.
//! - `discover`: keys merged into the default discovery result (null removes).
//! - `elements`: default snapshot elements.
//! - `revision`: initial native revision; `force_revision` overrides it;
//!   `auto_revision` makes every snapshot advance it (reset by `open`).
//! - `surface_epoch`, `input_target`, `gesture_backends`, `mutations_enabled`.
//! - `release`: behaviour of `--release-input`
//!   (`{"receipt":"ok"|"none"|"false"|"raw","raw":"..","exit_code":0,"delay_ms":0}`).
//! - `ops`: `{ "<op>": [step, ...] }`. Each request consumes the next step of
//!   its op once (`"repeat": true` keeps it forever). A step may carry
//!   `when` (subset match against the request; a mismatch does not consume),
//!   `delay_ms`, `until_cancel` (wait for a matching `cancel_input`, then
//!   answer with `on_cancel`), `result` (replaces the default result),
//!   `merge` (merged into the default result, null removes a key), `error`
//!   (`{"code":..,"may_have_executed":..}`), `top_may_have_executed`,
//!   `request_id` (reply with another id), `raw` (send this line instead),
//!   `partial` (send bytes without a newline and then hang), `extra_lines`,
//!   `hang`, `exit` (exit without a reply), `exit_after_reply`,
//!   `set_revision`.
//!
//! String values `"$session_id"`, `"$target_id"`, `"$element_id"` and
//! `"$request_id"` inside results are replaced from the request.

use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    env,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==";

struct Log {
    file: Option<File>,
    start: Instant,
}

impl Log {
    fn write(&mut self, mut event: Value) {
        event["at_ms"] = json!(self.start.elapsed().as_millis() as u64);
        if let Some(file) = &mut self.file {
            let mut line = event.to_string();
            line.push('\n');
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
    }
}

type SharedLog = Arc<Mutex<Log>>;

fn log(shared: &SharedLog, event: Value) {
    if let Ok(mut log) = shared.lock() {
        log.write(event);
    }
}

fn script() -> Value {
    // The environment names the script in every mode, including
    // `--release-input`. Without it the script is the application path.
    let path = env::var_os("FAKE_DESKTOP_SCRIPT").or_else(|| {
        let args: Vec<String> = env::args().collect();
        value_after(&args, "--app-path").map(Into::into)
    });
    let Some(path) = path else {
        return json!({});
    };
    for _ in 0..50 {
        if let Some(value) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        {
            return value;
        }
        thread::sleep(Duration::from_millis(10));
    }
    json!({})
}

fn open_log(script: &Value) -> Option<File> {
    let path = script["log"].as_str()?;
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn coordinate_space() -> &'static str {
    if cfg!(target_os = "macos") {
        "desktop_points_top_left"
    } else {
        "desktop_physical_pixels"
    }
}

fn merge(target: &mut Value, patch: &Value) {
    let (Some(target), Some(patch)) = (target.as_object_mut(), patch.as_object()) else {
        return;
    };
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
        } else if value.is_object() && target.get(key).is_some_and(Value::is_object) {
            merge(target.get_mut(key).unwrap(), value);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn substitute(value: &mut Value, request: &Value) {
    match value {
        Value::String(text) => {
            if let Some(name) = text.strip_prefix('$')
                && let Some(replacement) = request.get(name)
            {
                *value = replacement.clone();
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| substitute(item, request)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|item| substitute(item, request)),
        _ => {}
    }
}

fn subset(request: &Value, when: &Value) -> bool {
    match (request, when) {
        (Value::Object(request), Value::Object(when)) => when.iter().all(|(key, expected)| {
            request
                .get(key)
                .is_some_and(|actual| subset(actual, expected))
        }),
        (actual, expected) => actual == expected,
    }
}

#[derive(Default)]
struct State {
    revision: u64,
    sessions: BTreeMap<String, bool>,
    confirmations: BTreeMap<String, String>,
    counter: u64,
    running: bool,
    managed: bool,
    consumed: BTreeMap<String, (String, usize)>,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let initial = script();
    let shared: SharedLog = Arc::new(Mutex::new(Log {
        file: open_log(&initial),
        start: Instant::now(),
    }));
    let adl: Vec<String> = env::vars()
        .map(|(key, _)| key)
        .filter(|key| key.to_ascii_uppercase().starts_with("ADL_"))
        .collect();
    log(&shared, json!({"event":"launch","args":args,"adl_env":adl}));
    if args.first().map(String::as_str) == Some("--release-input") {
        release(&initial, &shared);
        return;
    }
    let app_id = value_after(&args, "--app-id").unwrap_or_default();
    let (sender, receiver) = mpsc::channel::<Value>();
    let reader_log = Arc::clone(&shared);
    thread::spawn(move || {
        for line in BufReader::new(std::io::stdin()).lines() {
            let Ok(line) = line else { break };
            let Ok(request) = serde_json::from_str::<Value>(&line) else {
                log(&reader_log, json!({"event":"malformed","line":line}));
                continue;
            };
            log(&reader_log, json!({"event":"arrived","request":request}));
            if sender.send(request).is_err() {
                return;
            }
        }
        log(&reader_log, json!({"event":"eof"}));
    });
    let mut state = State {
        revision: initial["revision"].as_u64().unwrap_or(1),
        running: initial["app"]["running"].as_bool().unwrap_or(false),
        managed: initial["app"]["managed"].as_bool().unwrap_or(false),
        ..State::default()
    };
    let mut queued: VecDeque<Value> = VecDeque::new();
    let mut stdout = std::io::stdout();
    loop {
        let request = match queued.pop_front() {
            Some(request) => request,
            None => match receiver.recv() {
                Ok(request) => request,
                Err(_) => return,
            },
        };
        let op = request["op"].as_str().unwrap_or_default().to_owned();
        if op == "cancel_input" {
            // A cancel that nobody was waiting for is only logged.
            log(
                &shared,
                json!({"event":"cancel_input_unmatched","request_id":request["request_id"]}),
            );
            continue;
        }
        let script = script();
        let step = next_step(&script, &mut state, &op, &request);
        let id = request["request_id"].clone();
        let mut step = step.unwrap_or_else(|| json!({}));
        if let Some(delay) = step["delay_ms"].as_u64() {
            let until = Instant::now() + Duration::from_millis(delay);
            let wait_for_cancel = step["until_cancel"].as_bool().unwrap_or(false);
            let mut cancelled = false;
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match receiver.recv_timeout(left.min(Duration::from_millis(10))) {
                    Ok(next) => {
                        if next["op"] == "cancel_input" && next["request_id"] == id {
                            log(&shared, json!({"event":"cancel_input","request_id":id}));
                            if wait_for_cancel {
                                cancelled = true;
                                break;
                            }
                        } else {
                            queued.push_back(next);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            if cancelled && let Some(on_cancel) = step.get("on_cancel").cloned() {
                step = on_cancel;
            }
        }
        if step["hang"].as_bool().unwrap_or(false) {
            log(&shared, json!({"event":"hang","op":op}));
            loop {
                thread::sleep(Duration::from_secs(3600));
            }
        }
        if step["exit"].as_bool().unwrap_or(false) {
            log(&shared, json!({"event":"exit","op":op}));
            std::process::exit(step["exit_code"].as_i64().unwrap_or(0) as i32);
        }
        if let Some(partial) = step["partial"].as_str() {
            let _ = stdout.write_all(partial.as_bytes());
            let _ = stdout.flush();
            log(&shared, json!({"event":"partial","op":op}));
            loop {
                thread::sleep(Duration::from_secs(3600));
            }
        }
        for line in step["extra_lines"].as_array().into_iter().flatten() {
            let _ = writeln!(stdout, "{}", line.as_str().unwrap_or_default());
        }
        let reply = if let Some(raw) = step["raw"].as_str() {
            raw.to_owned()
        } else {
            let mut reply = answer(&script, &mut state, &app_id, &args, &op, &request, &step);
            if let Some(id) = step["request_id"].as_str() {
                reply["request_id"] = json!(id);
            }
            reply.to_string()
        };
        let mut reply = reply;
        if let Some(length) = step["pad_to"].as_u64() {
            while (reply.len() as u64) < length {
                reply.push(' ');
            }
        }
        // Logged first: the engine may send its next request the instant it reads
        // the reply, and the log must never show that request as earlier.
        log(
            &shared,
            json!({"event":"reply","op":op,"request_id":request["request_id"]}),
        );
        let _ = writeln!(stdout, "{reply}");
        let _ = stdout.flush();
        if let Some(revision) = step["set_revision"].as_u64() {
            state.revision = revision;
        }
        if step["exit_after_reply"].as_bool().unwrap_or(false) {
            std::process::exit(0);
        }
    }
}

fn value_after(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn release(script: &Value, shared: &SharedLog) {
    let release = &script["release"];
    if let Some(delay) = release["delay_ms"].as_u64() {
        thread::sleep(Duration::from_millis(delay));
    }
    let receipt = release["receipt"].as_str().unwrap_or("ok");
    let line = match receipt {
        "ok" => Some(json!({"released_input":true}).to_string()),
        "false" => Some(json!({"released_input":false}).to_string()),
        "raw" => release["raw"].as_str().map(str::to_owned),
        _ => None,
    };
    if let Some(line) = line {
        println!("{line}");
    }
    log(shared, json!({"event":"release","receipt":receipt}));
    if release["hang"].as_bool().unwrap_or(false) {
        loop {
            thread::sleep(Duration::from_secs(3600));
        }
    }
    std::process::exit(release["exit_code"].as_i64().unwrap_or(0) as i32);
}

fn next_step(script: &Value, state: &mut State, op: &str, request: &Value) -> Option<Value> {
    let steps = script["ops"][op].as_array()?;
    let signature = Value::Array(steps.clone()).to_string();
    let entry = state
        .consumed
        .entry(op.to_owned())
        .or_insert_with(|| (signature.clone(), 0));
    if entry.0 != signature {
        *entry = (signature, 0);
    }
    let step = steps.get(entry.1)?;
    if let Some(when) = step.get("when")
        && !subset(request, when)
    {
        return None;
    }
    if !step["repeat"].as_bool().unwrap_or(false) {
        entry.1 += 1;
    }
    Some(step.clone())
}

fn window(script: &Value) -> Value {
    let mut window = json!({"bounds":{"x":-10.0,"y":20.0,"width":640.0,"height":480.0,
        "coordinate_space":coordinate_space()},"display_ids":["display-1"],"minimized":false});
    merge(&mut window, &script["window"]);
    window
}

fn target(script: &Value, app_id: &str) -> Value {
    let mut target = json!({
        "target_id": script["target_id"].as_str().unwrap_or("t_fixture"),
        "application_id": app_id,
        "label": script["label"].as_str().unwrap_or("Fixture window"),
        "window": window(script),
    });
    merge(&mut target, &script["target"]);
    target
}

fn default_elements() -> Value {
    json!([
        {"id":"e_ok","role":"button","name":"OK","enabled":true},
        {"id":"e_name","role":"textbox","name":"Name","value":"","enabled":true},
        {"id":"e_pwd","role":"textbox","name":"Password","value":"hunter2-secret","enabled":true,"sensitive":true}
    ])
}

fn error(code: &str, may_have_executed: bool) -> Value {
    json!({"code":code,"may_have_executed":may_have_executed})
}

fn answer(
    script: &Value,
    state: &mut State,
    app_id: &str,
    args: &[String],
    op: &str,
    request: &Value,
    step: &Value,
) -> Value {
    let id = request["request_id"].clone();
    if let Some(error) = step.get("error") {
        let mut reply = json!({"request_id":id,"ok":false,"error":error});
        if let Some(flag) = step["top_may_have_executed"].as_bool() {
            reply["may_have_executed"] = json!(flag);
        }
        return reply;
    }
    let mut result = match step.get("result") {
        Some(result) => result.clone(),
        None => match default_result(script, state, app_id, args, op, request) {
            Ok(result) => result,
            Err(error) => return json!({"request_id":id,"ok":false,"error":error}),
        },
    };
    if let Some(patch) = step.get("merge") {
        merge(&mut result, patch);
    }
    substitute(&mut result, request);
    json!({"request_id":id,"ok":true,"result":result})
}

fn default_result(
    script: &Value,
    state: &mut State,
    app_id: &str,
    args: &[String],
    op: &str,
    request: &Value,
) -> Result<Value, Value> {
    state.counter += 1;
    let session_known = |state: &State| {
        request["session_id"]
            .as_str()
            .is_some_and(|id| state.sessions.contains_key(id))
    };
    Ok(match op {
        "discover" => {
            let targets = script
                .get("targets")
                .cloned()
                .unwrap_or_else(|| json!([target(script, app_id)]));
            let mut result = json!({
                "protocol_version": 2,
                "targets": targets,
                "mutations_enabled": script["mutations_enabled"].as_bool().unwrap_or(true),
                "autofocusing_disabled": true,
                "focus_control": "probe_guarded_semantic",
                "visual_capture": args.iter().any(|arg| arg == "--visual-enabled"),
            });
            if args.iter().any(|arg| arg == "--interactive-config") {
                result["interactive_input"] = json!(true);
                result["gesture_backends"] = script
                    .get("gesture_backends")
                    .cloned()
                    .unwrap_or_else(|| json!(["mouse_drag", "scroll_swipe"]));
            }
            merge(&mut result, &script["discover"]);
            result
        }
        "open" => {
            let id = format!("session-{}", state.counter);
            state.sessions.insert(
                id.clone(),
                request["mode"].as_str() == Some("interactive_desktop"),
            );
            if script["auto_revision"].as_bool().unwrap_or(false) {
                state.revision = 0;
            }
            json!({"session_id":id,"target_id":request["target_id"]})
        }
        "snapshot" => {
            if !session_known(state) {
                return Err(error("E_NO_SESSION", false));
            }
            let advanced =
                state.revision + u64::from(script["auto_revision"].as_bool().unwrap_or(false));
            let revision = script["force_revision"].as_u64().unwrap_or(advanced);
            state.revision = revision;
            json!({"revision":revision,
                "elements":script.get("elements").cloned().unwrap_or_else(default_elements),
                "truncated":false})
        }
        "act" => {
            if !session_known(state) {
                return Err(error("E_NO_SESSION", false));
            }
            if request["expected_revision"].as_u64() != Some(state.revision) {
                return Err(error("E_STALE_REVISION", false));
            }
            state.revision += 1;
            json!({"applied":true,"action":request["action"],"revision":state.revision,"focus_moved":false})
        }
        "close" => {
            if state
                .sessions
                .remove(request["session_id"].as_str().unwrap_or_default())
                .is_none()
            {
                return Err(error("E_NO_SESSION", false));
            }
            json!({"closed":true})
        }
        "application" => {
            let before = state.managed;
            match request["action"].as_str() {
                Some("launch") => {
                    state.running = true;
                    state.managed = true;
                    json!({"running":true,"managed":true,"changed":!before})
                }
                Some("quit") => {
                    let was = state.managed;
                    state.running = false;
                    state.managed = false;
                    state.sessions.clear();
                    json!({"running":false,"managed":false,"changed":was})
                }
                _ => json!({"running":state.running,"managed":state.managed,"changed":false}),
            }
        }
        "capture" => {
            let interactive = state
                .sessions
                .get(request["session_id"].as_str().unwrap_or_default())
                .copied()
                .ok_or_else(|| error("E_NO_SESSION", false))?;
            let mut result = json!({
                "png_base64": PNG,
                "captured_at": "2026-11-28T22:00:00.000Z",
                "coordinate_space": "window_pixels",
                "viewport": {"width":2,"height":2,"scroll_x":0.0,"scroll_y":0.0,"device_scale_factor":1.0},
                "source_to_desktop": {"origin_x":-10.0,"origin_y":20.0,"scale_x":1.0,"scale_y":1.0,
                    "coordinate_space":coordinate_space()},
                "surface_epoch": script["surface_epoch"].as_str().unwrap_or("fixture-epoch"),
                "redacted": false,
            });
            if interactive {
                result["input_token"] = json!(format!("native-token-{}", state.counter));
            }
            result
        }
        "prepare_input" => {
            let action = request["action"].as_str().unwrap_or("click").to_owned();
            let confirmation = format!("native-confirmation-{}", state.counter);
            state
                .confirmations
                .insert(confirmation.clone(), action.clone());
            let mut target = if action == "fill" {
                json!({"role":"textbox","name":"Name","enabled":true,"focused":true,"editable":true})
            } else {
                json!({"role":"button","name":"OK","enabled":true,"focused":true,"editable":false})
            };
            merge(&mut target, &script["input_target"]);
            // The helper checks the caller's expectation itself and answers an
            // ordinary mismatch with a plain error, as the real helpers do.
            let expected = &request["expected_target"];
            if ["role", "name"]
                .iter()
                .any(|key| expected.get(key).is_some_and(|want| *want != target[*key]))
            {
                return Err(error("E_TARGET_MISMATCH", false));
            }
            json!({"confirmation_id":confirmation,"expires_in_ms":20000,"action":action,
                "target":target,"pointer_on_target":true,"focus_matches_target":target["focused"]})
        }
        "commit_input" => {
            let confirmation = request["confirmation_id"].as_str().unwrap_or_default();
            let action = state
                .confirmations
                .remove(confirmation)
                .ok_or_else(|| error("E_STALE_STATE", false))?;
            json!({"released_input":true,"verified":"input_sequence_completed","action":action})
        }
        "gesture" => {
            let backend = match (request["kind"].as_str(), request["swipe_backend"].as_str()) {
                (Some("drag"), _) => "mouse_drag",
                (_, Some("touch")) => "touch_swipe",
                _ => "scroll_swipe",
            };
            json!({"released_input":true,"verified":"input_sequence_completed",
                "kind":request["kind"],
                "points_executed":request["points"].as_array().map_or(0, Vec::len),
                "backend":backend})
        }
        _ => return Err(error("E_BAD_REQUEST", false)),
    })
}
