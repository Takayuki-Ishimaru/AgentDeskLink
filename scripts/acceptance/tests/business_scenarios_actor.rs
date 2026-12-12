//! Port of tests/business-scenarios-actor.test.mjs. Each test carries the original title.

use adl_acceptance::{
    actor::{run_scenario, McpActor, Prepare, Signal, StageContext, StageError, StageRunner, ToolClient},
    scenarios::{Scenario, Stage},
};
use serde_json::{json, Map, Value};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

fn wire(data: Value) -> Value {
    json!({"content": [{"type": "text", "text": data.to_string()}]})
}

#[derive(Default)]
struct Shared {
    revision: u64,
    result: bool,
    closed: usize,
    amount: String,
    desktop: bool,
    calls: Vec<(String, Value)>,
}

#[derive(Clone)]
struct Fixture {
    hang: bool,
    shared: Arc<Mutex<Shared>>,
}

impl Fixture {
    fn new(hang: bool) -> Self {
        Self { hang, shared: Arc::new(Mutex::new(Shared { revision: 1, ..Shared::default() })) }
    }
    fn count(&self, tool: &str) -> usize {
        self.shared.lock().unwrap().calls.iter().filter(|(n, _)| n == tool).count()
    }
    fn closed(&self) -> usize {
        self.shared.lock().unwrap().closed
    }
}

impl ToolClient for Fixture {
    fn call_tool(&self, name: &str, args: &Value, _timeout: Duration, signal: &Signal) -> Result<Value, StageError> {
        self.shared.lock().unwrap().calls.push((name.to_owned(), args.clone()));
        match name {
            "adl_targets" => Ok(wire(json!({
                "ok": true,
                "targets": [{"target_id": "t", "application_id": "test.business", "capture_only": false}],
            }))),
            "adl_open" => {
                let mut s = self.shared.lock().unwrap();
                s.desktop = args.get("target_id").is_some();
                Ok(wire(json!({"ok": true, "session_id": "s", "revision": s.revision})))
            }
            "adl_observe" => {
                if self.hang {
                    while !signal.aborted() {
                        thread::sleep(Duration::from_millis(2));
                    }
                    return Err(StageError::new("E_CANCELLED", "cancelled"));
                }
                let s = self.shared.lock().unwrap();
                let result_line = format!("RESULT {}", json!({"amount": s.amount.parse::<f64>().unwrap_or(0.0)}));
                let elements = if args["view"] == "semantic" {
                    // The Rust server's browser contract: controls list the actions allowed on them.
                    vec![
                        json!({"id": "f", "role": "input", "name": "amount", "actions": ["fill"]}),
                        json!({"id": "run", "role": "button", "name": "Run workflow", "actions": ["click"]}),
                    ]
                } else if s.desktop {
                    let mut list = vec![
                        json!({"id": "f", "role": "textbox", "name": "amount", "value": s.amount, "enabled": true}),
                        json!({"id": "run", "role": "button", "name": "Run workflow", "enabled": true}),
                    ];
                    if s.result {
                        list.push(json!({"id": "r", "role": "status", "name": result_line, "enabled": true}));
                    }
                    list
                } else {
                    // Browser text view: one document element holding the page text.
                    let text = if s.result { format!("Case\n{result_line}\namount") } else { "Case\nReady\namount".into() };
                    vec![json!({"id": "e1", "role": "document", "name": "Case", "value": text})]
                };
                Ok(wire(json!({"ok": true, "revision": s.revision, "elements": elements})))
            }
            "adl_act" => {
                let mut s = self.shared.lock().unwrap();
                assert_eq!(args["expected_revision"], s.revision, "actor used a stale revision");
                if args["action"] == "fill" {
                    assert_eq!(args["element_id"], "f");
                    s.amount = args["value"].as_str().unwrap().to_owned();
                } else {
                    assert_eq!(args["element_id"], "run");
                    s.result = true;
                }
                s.revision += 1;
                Ok(wire(json!({"ok": true, "revision": s.revision})))
            }
            "adl_close" => {
                self.shared.lock().unwrap().closed += 1;
                Ok(wire(json!({"ok": true, "closed": true})))
            }
            other => panic!("unexpected tool {other}"),
        }
    }
}

fn stage(surface: &str, workflow: &str, inputs: Value, expected: Value) -> Stage {
    Stage {
        surface: surface.into(),
        workflow: workflow.into(),
        inputs: inputs.as_object().cloned().unwrap_or_default(),
        expected,
    }
}

fn amount_input(value: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("amount".into(), json!(value));
    map
}

fn actor_uses_real_tool_contract(surface: &str) {
    let fixture = Fixture::new(false);
    let actor = McpActor::new(fixture.clone(), Duration::from_millis(1000), Duration::from_millis(2000));
    let context = StageContext {
        browser_url: Some("http://127.0.0.1/case/B01/0".into()),
        desktop_application_id: Some("test.business".into()),
        signal: None,
    };
    let result = actor.run_stage(&stage(surface, "test", json!({}), json!({})), &amount_input("4200"), &context).unwrap();
    assert_eq!(result, json!({"amount": 4200.0}));
    assert_eq!(fixture.closed(), 1);
    let open = fixture.shared.lock().unwrap().calls.iter().find(|(n, _)| n == "adl_open").cloned().unwrap();
    assert_eq!(open.1["mode"], if surface == "browser" { "strict_isolated" } else { "background_semantic" });
    assert_eq!(fixture.count("adl_act"), 2);
    let records = actor.records();
    assert!(records.len() >= 5);
    assert!(records.iter().all(|r| r.duration_ms.is_finite() && r.request_bytes > 0 && r.response_bytes > 0));
}

/// actor uses real tool contract and fresh revisions on browser
#[test]
fn actor_uses_real_tool_contract_and_fresh_revisions_on_browser() {
    actor_uses_real_tool_contract("browser");
}

/// actor uses real tool contract and fresh revisions on desktop
#[test]
fn actor_uses_real_tool_contract_and_fresh_revisions_on_desktop() {
    actor_uses_real_tool_contract("desktop");
}

/// actor stage timeout cancels pending calls, closes the session, and sends no late input
#[test]
fn actor_stage_timeout_cancels_pending_calls_closes_the_session_and_sends_no_late_input() {
    let fixture = Fixture::new(true);
    let actor = McpActor::new(fixture.clone(), Duration::from_millis(1000), Duration::from_millis(60));
    let context = StageContext { browser_url: Some("http://127.0.0.1".into()), ..StageContext::default() };
    let started = Instant::now();
    let outcome = actor.run_stage(&stage("browser", "test", json!({}), json!({})), &amount_input("5"), &context);
    assert!(outcome.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(fixture.count("adl_act"), 0);
    assert_eq!(fixture.closed(), 1);
}

struct Scripted {
    inputs: Mutex<Vec<Map<String, Value>>>,
    fail: Mutex<bool>,
}

impl StageRunner for Scripted {
    fn run_stage(&self, stage: &Stage, values: &Map<String, Value>, _: &StageContext) -> Result<Value, StageError> {
        self.inputs.lock().unwrap().push(values.clone());
        if *self.fail.lock().unwrap() {
            return Err(StageError::new("E_FOCUS_CHANGED", "focus changed"));
        }
        Ok(if stage.workflow == "a" {
            json!({"total": 42})
        } else {
            json!({"amount": values["amount"].as_str().unwrap().parse::<f64>().unwrap()})
        })
    }
    fn records(&self) -> Vec<adl_acceptance::actor::CallRecord> {
        Vec::new()
    }
}

/// cross-surface scenario transfers actual observed results and stops after a failed prefix
#[test]
fn cross_surface_scenario_transfers_actual_observed_results_and_stops_after_a_failed_prefix() {
    let stages = vec![
        stage("browser", "a", json!({"amount": "42"}), json!({"total": 42})),
        stage("desktop", "b", json!({"amount": {"from_result": {"stage": 0, "key": "total"}}}), json!({"amount": 42})),
    ];
    let scenario = Scenario { id: "X".into(), name: "Transfer".into(), category: "cross".into(), stages };
    let actor = Scripted { inputs: Mutex::new(Vec::new()), fail: Mutex::new(false) };
    let prepared = Mutex::new(Vec::new());
    let prepare = |_: &Scenario, index: usize| -> Result<Option<StageContext>, StageError> {
        prepared.lock().unwrap().push(index);
        Ok(None)
    };
    let prepare: Prepare = &prepare;
    let result = run_scenario(&scenario, &actor, Some(prepare), &StageContext::default());
    assert_eq!(result["ok"], true);
    let seen: Vec<Value> = actor.inputs.lock().unwrap().iter().map(|m| Value::Object(m.clone())).collect();
    assert_eq!(seen, vec![json!({"amount": "42"}), json!({"amount": "42"})]);
    assert_eq!(*prepared.lock().unwrap(), vec![0, 1]);
    actor.inputs.lock().unwrap().clear();
    *actor.fail.lock().unwrap() = true;
    let failed = run_scenario(&scenario, &actor, Some(prepare), &StageContext::default());
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["error"]["code"], "E_FOCUS_CHANGED");
    assert_eq!(failed["stages"][1]["status"], "not_executed");
}
