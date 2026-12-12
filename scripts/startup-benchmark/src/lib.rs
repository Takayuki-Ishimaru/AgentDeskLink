use serde_json::{Map, Value, json};
use std::{ffi::OsString, path::PathBuf};

const STAGES: &[&str] = &[
    "initialization",
    "browser_launch",
    "context_creation",
    "page_creation",
    "navigation",
    "session_initialization",
    "adapter_open",
    "first_observation",
];
const MAX_SAFE_COUNTER: f64 = 9_007_199_254_740_991.0;
const MAX_STAGE_MILLISECONDS: f64 = 120_000.0;

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub attempts: u32,
    pub server: Option<PathBuf>,
    pub chromium: Option<PathBuf>,
    pub output: Option<PathBuf>,
}

pub fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Options, &'static str> {
    let mut attempts = None;
    let mut server = None;
    let mut chromium = None;
    let mut output = None;
    let mut args = args.into_iter();
    while let Some(option) = args.next() {
        let value = args
            .next()
            .filter(|value| !value.to_string_lossy().starts_with("--"))
            .ok_or("missing option value")?;
        let path = match option.to_str() {
            Some("--attempts") if attempts.is_none() => {
                let number = value
                    .to_str()
                    .filter(|value| value.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|n| (1..=10).contains(n))
                    .ok_or("invalid attempts")?;
                attempts = Some(number);
                continue;
            }
            Some("--server") => &mut server,
            Some("--chromium") => &mut chromium,
            Some("--output") => &mut output,
            _ => return Err("unknown or duplicate option"),
        };
        if path.is_some() || value.to_string_lossy().trim().is_empty() {
            return Err("invalid or duplicate path");
        }
        *path = Some(PathBuf::from(value));
    }
    Ok(Options {
        attempts: attempts.unwrap_or(3),
        server,
        chromium,
        output,
    })
}

pub fn summarize(attempts: &[Value]) -> Value {
    let successes = attempts
        .iter()
        .filter(|attempt| attempt["success"] == true)
        .count();
    let total = attempts.len();
    json!({
        "total_attempts":total,"successes":successes,"failures":total-successes,
        "first_attempt_success":attempts.first().map(|attempt| attempt["success"] == true),
        "first_attempt_success_rate":if total == 0 { 0.0 } else { successes as f64 / total as f64 },
        "retries":0,
    })
}

fn sanitized(value: &Value) -> Option<Value> {
    let source = value.as_object()?;
    let last = source
        .get("last")
        .and_then(Value::as_object)
        .unwrap_or(source);
    let mut result = Map::new();
    for key in ["attempts", "successful", "failed", "running"] {
        if let Some(number) = source
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.fract() == 0.0 && (0.0..=MAX_SAFE_COUNTER).contains(n))
        {
            result.insert(key.into(), json!(number as u64));
        }
    }
    if let Some(value) = last
        .get("outcome")
        .and_then(Value::as_str)
        .filter(|value| matches!(*value, "running" | "succeeded" | "failed"))
    {
        result.insert("outcome".into(), json!(value));
    }
    if let Some(value) = last
        .get("failed_stage")
        .and_then(Value::as_str)
        .filter(|stage| STAGES.contains(stage))
    {
        result.insert("failed_stage".into(), json!(value));
    }
    if let Some(value) = source
        .get("first_attempt_succeeded")
        .and_then(Value::as_bool)
    {
        result.insert("first_attempt_succeeded".into(), json!(value));
    }
    if let Some(stages) = last.get("stages_ms").and_then(Value::as_object) {
        let known: Map<String, Value> = STAGES
            .iter()
            .filter_map(|stage| {
                let ms = stages.get(*stage)?.as_f64()?;
                (0.0..=MAX_STAGE_MILLISECONDS)
                    .contains(&ms)
                    .then(|| ((*stage).to_owned(), json!(ms.round() as u64)))
            })
            .collect();
        if !known.is_empty() {
            result.insert("stages_ms".into(), Value::Object(known));
        }
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

pub fn diagnostics(
    capabilities: Option<&Value>,
    browser: Option<&Value>,
) -> (Option<&'static str>, Option<Value>) {
    if let Some(capabilities) = capabilities {
        if let Some(startup) = capabilities.get("startup") {
            let nested: Map<String, Value> = ["sessions", "browser"]
                .into_iter()
                .filter_map(|name| Some((name.to_owned(), sanitized(startup.get(name)?)?)))
                .collect();
            if !nested.is_empty() {
                return (Some("capabilities"), Some(Value::Object(nested)));
            }
        }
        for candidate in [
            "browser_startup_diagnostics",
            "startup_diagnostics",
            "browser_startup",
            "startup",
        ] {
            if let Some(data) = capabilities.get(candidate).and_then(sanitized) {
                return (Some("capabilities"), Some(data));
            }
        }
    }
    match browser.and_then(sanitized) {
        Some(data) => (Some("browser.startupDiagnostics"), Some(data)),
        None => (None, None),
    }
}
