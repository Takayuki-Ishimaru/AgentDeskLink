//! Scripted MCP acceptance actor and scenario runner for the fixed business scenarios.
//! All acting goes through the real MCP tool-call contract; no direct browser access, no
//! fixture mutation, no model billed-token claims (`token_budget` is a response-size budget only).

use crate::{
    deep_equal,
    scenarios::{Scenario, Stage},
};
use serde_json::{json, Map, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

pub const RESULT_PREFIX: &str = "RESULT ";
const OBSERVE_TOKEN_BUDGET: u64 = 8000;
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(5000);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_POLL_ITERATIONS: usize = 1000;

/// Cooperative cancellation: an explicit flag, an optional deadline and an optional parent.
#[derive(Clone, Default)]
pub struct Signal {
    flag: Arc<AtomicBool>,
    deadline: Option<Instant>,
    parent: Option<Box<Signal>>,
}

impl Signal {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_timeout(timeout: Duration) -> Self {
        Self { deadline: Some(Instant::now() + timeout), ..Self::default() }
    }
    pub fn child(&self, timeout: Option<Duration>) -> Self {
        Self {
            flag: Arc::default(),
            deadline: timeout.map(|t| Instant::now() + t),
            parent: Some(Box::new(self.clone())),
        }
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Release);
    }
    pub fn aborted(&self) -> bool {
        self.flag.load(Ordering::Acquire)
            || self.deadline.is_some_and(|d| Instant::now() >= d)
            || self.parent.as_ref().is_some_and(|p| p.aborted())
    }
    /// Sleep up to `duration`, returning early once the signal is aborted.
    pub fn sleep(&self, duration: Duration) {
        let end = Instant::now() + duration;
        while !self.aborted() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(Duration::from_millis(5)));
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StageError {
    pub code: String,
    pub message: String,
    pub may_have_executed: bool,
}

impl StageError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), may_have_executed: false }
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("E_INTERNAL", message)
    }
    pub fn cancelled() -> Self {
        Self::new("E_CANCELLED", "Operation cancelled.")
    }
    pub fn to_json(&self) -> Value {
        json!({"code": self.code, "message": safe_message(&self.message), "may_have_executed": self.may_have_executed})
    }
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

pub fn safe_message(text: &str) -> String {
    if text.chars().count() > 512 {
        let head: String = text.chars().take(509).collect();
        format!("{head}...")
    } else {
        text.to_owned()
    }
}

/// One MCP `tools/call`. Returns the MCP result object (`{content: [...]}`).
pub trait ToolClient: Send + Sync {
    fn call_tool(&self, name: &str, arguments: &Value, timeout: Duration, signal: &Signal)
        -> Result<Value, StageError>;
}

/// What a scenario stage needs from an actor.
pub trait StageRunner: Send + Sync {
    fn run_stage(&self, stage: &Stage, inputs: &Map<String, Value>, context: &StageContext) -> Result<Value, StageError>;
    fn records(&self) -> Vec<CallRecord>;
}

#[derive(Clone, Default)]
pub struct StageContext {
    pub browser_url: Option<String>,
    pub desktop_application_id: Option<String>,
    pub signal: Option<Signal>,
}

impl StageContext {
    fn patched(&self, patch: &StageContext) -> StageContext {
        StageContext {
            browser_url: patch.browser_url.clone().or_else(|| self.browser_url.clone()),
            desktop_application_id: patch
                .desktop_application_id
                .clone()
                .or_else(|| self.desktop_application_id.clone()),
            signal: patch.signal.clone().or_else(|| self.signal.clone()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct CallRecord {
    pub tool: String,
    pub args: Value,
    pub duration_ms: f64,
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub response: Option<Value>,
    pub error: Option<Value>,
}

impl CallRecord {
    pub fn to_json(&self) -> Value {
        let mut row = json!({
            "tool": self.tool, "args": self.args, "duration_ms": self.duration_ms,
            "request_bytes": self.request_bytes, "response_bytes": self.response_bytes,
        });
        if let Some(response) = &self.response {
            row["response"] = response.clone();
        }
        if let Some(error) = &self.error {
            row["error"] = error.clone();
        }
        row
    }
}

fn byte_size(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

/// A control the actor may drive. Desktop elements carry a role and `enabled` (only `false` is stated);
/// browser elements of the semantic view list the actions the server allows on them.
fn control_for(element: &Value, browser: bool, role: &str, action: &str) -> bool {
    if browser {
        element["actions"].as_array().is_some_and(|actions| actions.iter().any(|a| a == action))
    } else {
        element["role"] == role && element["enabled"] != false
    }
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Resolve one stage input value. `from_result` references read ONLY from earlier actual
/// result objects, validated against that stage's expected object first.
fn resolve_value(value: &Value, results: &[StageOutcome], scenario: &Scenario) -> Result<Value, StageError> {
    let Some(reference) = value.as_object().and_then(|o| o.get("from_result")).filter(|v| !v.is_null()) else {
        return Ok(value.clone());
    };
    let stage = reference["stage"].as_u64().map(|s| s as usize);
    let key = reference["key"].as_str().unwrap_or("");
    let label = stage.map_or("?".to_owned(), |s| s.to_string());
    let earlier = stage.and_then(|s| results.get(s)).filter(|r| r.passed);
    let Some(actual) = earlier.and_then(|r| r.actual.as_ref()) else {
        return Err(StageError::internal(format!("from_result stage {label} has no actual result")));
    };
    let expected = stage.and_then(|s| scenario.stages.get(s)).map(|s| &s.expected);
    if !expected.and_then(Value::as_object).is_some_and(|o| o.contains_key(key)) {
        return Err(StageError::internal(format!("from_result stage {label} key {key} is not an expected field")));
    }
    if !deep_equal(actual, expected.expect("checked")) {
        return Err(StageError::internal(format!(
            "from_result stage {label} actual result does not match its expected object"
        )));
    }
    scalar_text(&actual[key])
        .map(Value::String)
        .ok_or_else(|| StageError::internal(format!("from_result stage {label} key {key} is not a scalar")))
}

struct StageOutcome {
    passed: bool,
    actual: Option<Value>,
}

type CallHook = Box<dyn FnMut(&Value) + Send>;

pub struct McpActor<C: ToolClient> {
    client: C,
    timeout: Duration,
    stage_timeout: Duration,
    on_call: Mutex<Option<CallHook>>,
    records: Mutex<Vec<CallRecord>>,
}

impl<C: ToolClient> McpActor<C> {
    pub fn new(client: C, timeout: Duration, stage_timeout: Duration) -> Self {
        Self { client, timeout, stage_timeout, on_call: Mutex::new(None), records: Mutex::new(Vec::new()) }
    }

    pub fn on_call(self, hook: impl FnMut(&Value) + Send + 'static) -> Self {
        *self.on_call.lock().expect("hook lock") = Some(Box::new(hook));
        self
    }

    pub fn client(&self) -> &C {
        &self.client
    }

    pub fn call(&self, tool: &str, args: &Value, signal: &Signal) -> Result<Value, StageError> {
        // A cancelled stage must never emit another request, even if the client returns instead of failing.
        if signal.aborted() {
            return Err(StageError::cancelled());
        }
        let started = Instant::now();
        let mut record = CallRecord {
            tool: tool.into(),
            args: args.clone(),
            duration_ms: 0.0,
            request_bytes: byte_size(&json!({"name": tool, "arguments": args})),
            response_bytes: 0,
            response: None,
            error: None,
        };
        let outcome = self.exchange(tool, args, signal, &mut record);
        record.duration_ms = started.elapsed().as_secs_f64() * 1000.0;
        if let Err(error) = &outcome {
            record.error = Some(json!({
                "code": error.code, "message": safe_message(&error.message), "may_have_executed": error.may_have_executed,
            }));
        }
        let row = record.to_json();
        self.records.lock().expect("records lock").push(record);
        if let Some(hook) = self.on_call.lock().expect("hook lock").as_mut() {
            hook(&row);
        }
        outcome
    }

    fn exchange(&self, tool: &str, args: &Value, signal: &Signal, record: &mut CallRecord) -> Result<Value, StageError> {
        let result = self.client.call_tool(tool, args, self.timeout, signal)?;
        if signal.aborted() {
            return Err(StageError::cancelled());
        }
        let text: String = result["content"]
            .as_array()
            .map(|parts| {
                parts
                    .iter()
                    .filter(|p| p["type"] == "text")
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .concat()
            })
            .unwrap_or_default();
        record.response_bytes = byte_size(&result);
        let data: Value = serde_json::from_str(&text).map_err(|e| StageError::internal(e.to_string()))?;
        if data["ok"] != true {
            let code = data["error"]["code"].as_str().unwrap_or("E_INTERNAL");
            return Err(StageError {
                code: code.into(),
                message: format!("{tool} failed: {code}"),
                may_have_executed: data["error"]["may_have_executed"] == true,
            });
        }
        record.response = Some(data.clone());
        Ok(data)
    }

    /// `semantic` selects the Rust server's actionable view (browser controls with their allowed
    /// actions); the default view carries the page text, which is where the RESULT line appears.
    fn observe(&self, signal: &Signal, session_id: &str, semantic: bool) -> Result<(Value, Vec<Value>), StageError> {
        let mut args = json!({"session_id": session_id, "token_budget": OBSERVE_TOKEN_BUDGET});
        if semantic {
            args["view"] = json!("semantic");
        }
        let data = self.call("adl_observe", &args, signal)?;
        Ok((data["revision"].clone(), data["elements"].as_array().cloned().unwrap_or_default()))
    }

    fn drive(
        &self,
        stage: &Stage,
        inputs: &Map<String, Value>,
        context: &StageContext,
        signal: &Signal,
        session: &mut Option<String>,
    ) -> Result<Value, StageError> {
        let open_args = if stage.surface == "desktop" {
            let application_id = context
                .desktop_application_id
                .as_deref()
                .ok_or_else(|| StageError::internal("context.desktopApplicationId is required for desktop stages"))?;
            let listed = self.call("adl_targets", &json!({"surface": "desktop"}), signal)?;
            let matches: Vec<&Value> = listed["targets"]
                .as_array()
                .map(|targets| {
                    targets
                        .iter()
                        .filter(|t| t["application_id"] == application_id && t["capture_only"] != true)
                        .collect()
                })
                .unwrap_or_default();
            if matches.len() != 1 {
                return Err(StageError::internal(format!(
                    "expected exactly one noncapture desktop target for {application_id}, found {}",
                    matches.len()
                )));
            }
            json!({"target_id": matches[0]["target_id"], "mode": "background_semantic"})
        } else {
            let url = context
                .browser_url
                .as_deref()
                .ok_or_else(|| StageError::internal("context.browserUrl is required for browser stages"))?;
            json!({"url": url, "mode": "strict_isolated"})
        };
        let opened = self.call("adl_open", &open_args, signal)?;
        let session_id = opened["session_id"].as_str().unwrap_or_default().to_owned();
        *session = Some(session_id.clone());
        let browser = stage.surface != "desktop";
        for (key, value) in inputs {
            let (revision, elements) = self.observe(signal, &session_id, browser)?;
            let field = elements
                .iter()
                .find(|e| e["name"] == key.as_str() && control_for(e, browser, "textbox", "fill"))
                .ok_or_else(|| StageError::internal(format!("no enabled textbox named {key}")))?;
            let text = scalar_text(value).unwrap_or_default();
            self.call(
                "adl_act",
                &json!({
                    "session_id": session_id, "expected_revision": revision, "action": "fill",
                    "element_id": field["id"], "value": text,
                }),
                signal,
            )?;
        }
        {
            let (revision, elements) = self.observe(signal, &session_id, browser)?;
            let run = elements
                .iter()
                .find(|e| e["name"] == "Run workflow" && control_for(e, browser, "button", "click"))
                .ok_or_else(|| StageError::internal("no enabled Run workflow button"))?;
            self.call(
                "adl_act",
                &json!({
                    "session_id": session_id, "expected_revision": revision, "action": "click",
                    "element_id": run["id"],
                }),
                signal,
            )?;
        }
        for _ in 0..MAX_POLL_ITERATIONS {
            let (_, elements) = self.observe(signal, &session_id, false)?;
            let hit = elements.iter().find_map(|e| {
                [&e["name"], &e["value"]]
                    .into_iter()
                    .filter_map(scalar_text)
                    .find_map(|text| text.lines().find(|line| line.starts_with(RESULT_PREFIX)).map(str::to_owned))
            });
            if let Some(source) = hit {
                return serde_json::from_str(&source[RESULT_PREFIX.len()..]).map_err(|e| StageError::internal(e.to_string()));
            }
            signal.sleep(POLL_INTERVAL);
            if signal.aborted() {
                return Err(StageError::internal("stage deadline exceeded while waiting for RESULT"));
            }
        }
        Err(StageError::internal("timed out waiting for RESULT"))
    }
}

impl<C: ToolClient> StageRunner for McpActor<C> {
    fn run_stage(&self, stage: &Stage, inputs: &Map<String, Value>, context: &StageContext) -> Result<Value, StageError> {
        let signal = match &context.signal {
            Some(parent) => parent.child(Some(self.stage_timeout)),
            None => Signal::with_timeout(self.stage_timeout),
        };
        let mut session = None;
        let outcome = self.drive(stage, inputs, context, &signal, &mut session);
        if let Some(session_id) = session {
            // Cleanup always runs, on a fresh signal, so a cancelled or aborted stage can still close its session.
            let _ = self.call("adl_close", &json!({"session_id": session_id}), &Signal::with_timeout(CLEANUP_TIMEOUT));
        }
        outcome
    }

    fn records(&self) -> Vec<CallRecord> {
        self.records.lock().expect("records lock").clone()
    }
}

pub type Prepare<'a> = &'a (dyn Fn(&Scenario, usize) -> Result<Option<StageContext>, StageError> + Sync);

pub fn run_scenario(
    scenario: &Scenario,
    actor: &dyn StageRunner,
    prepare_stage: Option<Prepare>,
    context: &StageContext,
) -> Value {
    let started = Instant::now();
    let mut stages: Vec<Value> = Vec::new();
    let mut results: Vec<StageOutcome> = Vec::new();
    let mut error: Option<Value> = None;
    for (index, stage) in scenario.stages.iter().enumerate() {
        if error.is_some() {
            stages.push(json!({
                "index": index, "surface": stage.surface, "workflow": stage.workflow, "status": "not_executed"
            }));
            results.push(StageOutcome { passed: false, actual: None });
            continue;
        }
        let mut entry = json!({
            "index": index, "surface": stage.surface, "workflow": stage.workflow, "status": "failed"
        });
        let attempt = (|| -> Result<(Map<String, Value>, Value), StageError> {
            let patch = prepare_stage.map(|prepare| prepare(scenario, index)).transpose()?.flatten();
            let stage_context = patch.map_or_else(|| context.clone(), |p| context.patched(&p));
            let mut values = Map::new();
            for (key, value) in &stage.inputs {
                values.insert(key.clone(), resolve_value(value, &results, scenario)?);
            }
            entry["inputs"] = Value::Object(values.clone());
            let actual = actor.run_stage(stage, &values, &stage_context)?;
            Ok((values, actual))
        })();
        match attempt {
            Ok((_, actual)) => {
                entry["actual"] = actual.clone();
                if deep_equal(&actual, &stage.expected) {
                    entry["status"] = json!("passed");
                    results.push(StageOutcome { passed: true, actual: Some(actual) });
                } else {
                    let failure = json!({
                        "code": "E_RESULT_MISMATCH",
                        "message": format!("stage {index} actual result does not match expected"),
                    });
                    entry["error"] = failure.clone();
                    error = Some(failure);
                    results.push(StageOutcome { passed: false, actual: None });
                }
            }
            Err(stage_error) => {
                let failure = stage_error.to_json();
                entry["error"] = failure.clone();
                error = Some(failure);
                results.push(StageOutcome { passed: false, actual: None });
            }
        }
        stages.push(entry);
    }
    let mut outcome = json!({
        "id": scenario.id, "name": scenario.name, "category": scenario.category,
        "ok": error.is_none(), "stages": stages, "duration_ms": 0,
    });
    if let Some(error) = error {
        outcome["error"] = error;
    }
    outcome["duration_ms"] = json!(started.elapsed().as_secs_f64() * 1000.0);
    outcome
}
