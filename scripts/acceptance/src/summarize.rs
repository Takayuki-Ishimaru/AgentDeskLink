//! Derive statistics from preserved raw runs; never rewrite raw evidence.

use crate::{deep_equal, num, write_json};
use serde_json::{json, Map, Value};
use std::{fs, path::Path};

const EVENT_KEYS: [&str; 4] = ["key_down_events", "pointer_events", "click_events", "scroll_events"];

const LIMITATIONS: [&str; 7] = [
    "Thirty local dummy business reproductions, real MCP/Chromium/AppKit; no production business services or model inference.",
    "Human phases overlap input types and include transition time; event counts, not phase names, establish actual activity.",
    "The fixture was the foreground application during startup/control and early typing; this is not a foreground noninterference pass.",
    "Observer source-PID counts are limited to the owned fixture/helper, with sampling gaps; they cannot prove universal noninterference.",
    "Scenario errors may follow successful earlier writes; a false may_have_executed on the final read does not establish rollback.",
    "Wire-byte totals include warmups; billed tokens and model usage were not measured.",
    "Existing masking implementation was left unchanged at the user request; two scenario failures remain.",
];

fn read(root: &Path, file: &str) -> Result<Value, String> {
    let text = fs::read_to_string(root.join(file)).map_err(|e| format!("{file}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{file}: {e}"))
}

fn check(condition: bool, message: &str) -> Result<(), String> {
    if condition {
        Ok(())
    } else {
        Err(format!("assertion failed: {message}"))
    }
}

fn ok(row: &Value) -> bool {
    row["ok"] == true
}

fn summarize_rows(rows: &[&Value]) -> Value {
    let mut errors = Map::new();
    for row in rows.iter().filter(|r| !ok(r)) {
        let code = row["error"]["code"].as_str().unwrap_or("unknown").to_owned();
        let count = errors.get(&code).and_then(Value::as_u64).unwrap_or(0) + 1;
        errors.insert(code, json!(count));
    }
    json!({"attempted": rows.len(), "passed": rows.iter().filter(|r| ok(r)).count(), "errors": errors})
}

fn activity(row: &Value, key: &str) -> f64 {
    row["human_activity"][key].as_f64().unwrap_or(0.0)
}

pub fn summarize(root: &Path) -> Result<Value, String> {
    let matrix = read(root, "matrix/summary.json")?;
    let results = read(root, "matrix/results.json")?;
    let human = read(root, "human/summary.json")?;
    let trials = read(root, "human/human-trials.json")?;
    let results_list = results.as_array().ok_or("matrix/results.json must be an array")?;
    let trial_list = trials.as_array().ok_or("human/human-trials.json must be an array")?;
    check(results_list.len() == 30, "results.length === 30")?;
    let mut ids: Vec<&str> = results_list.iter().filter_map(|r| r["id"].as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    check(ids.len() == 30, "30 distinct scenario IDs")?;
    check(matrix["attempted"].as_u64() == Some(results_list.len() as u64), "matrix.attempted equals results")?;
    check(
        matrix["passed"].as_u64() == Some(results_list.iter().filter(|r| ok(r)).count() as u64),
        "matrix.passed equals passing results",
    )?;
    check(human["scripted_trials"].as_u64() == Some(trial_list.len() as u64), "human.scripted_trials equals trials")?;
    check(
        deep_equal(&matrix["source_hashes"], &human["source_hashes"]),
        "Both measurements must use the same source and executables",
    )?;
    let active: Vec<&Value> = trial_list.iter().filter(|r| r["label"] != "control").collect();
    let native: Vec<&Value> = active.iter().map(|r| &r["native"]).collect();
    let browser: Vec<&Value> = active.iter().map(|r| &r["browser"]).collect();
    let mut phases = Vec::new();
    for phase in human["phases"].as_array().ok_or("human.phases must be an array")? {
        let own: Vec<&Value> = trial_list.iter().filter(|r| r["label"] == phase["label"]).collect();
        let own_native: Vec<&Value> = own.iter().map(|r| &r["native"]).collect();
        let own_browser: Vec<&Value> = own.iter().map(|r| &r["browser"]).collect();
        check(phase["native"]["attempted"].as_u64() == Some(own.len() as u64), "phase attempted equals trials")?;
        check(
            phase["native"]["passed"].as_u64() == Some(own_native.iter().filter(|r| ok(r)).count() as u64),
            "phase native passed",
        )?;
        check(
            phase["browser"]["passed"].as_u64() == Some(own_browser.iter().filter(|r| ok(r)).count() as u64),
            "phase browser passed",
        )?;
        phases.push(json!({
            "label": phase["label"], "duration_ms": phase["duration_ms"],
            "native": summarize_rows(&own_native), "browser": summarize_rows(&own_browser),
            "monitor": phase["monitor"],
        }));
    }
    let mut counts = Map::new();
    let sum_keys = [
        "samples", EVENT_KEYS[0], EVENT_KEYS[1], EVENT_KEYS[2], EVENT_KEYS[3], "foreground_transitions",
        "focus_transitions", "probe_errors", "ai_sourced_input_events", "target_focus_samples",
        "target_foreground_samples",
    ];
    for key in sum_keys {
        let total: f64 = phases
            .iter()
            .filter(|p| p["label"] != "control")
            .map(|p| p["monitor"][key].as_f64().unwrap_or(0.0))
            .sum();
        counts.insert(key.into(), num(total));
    }
    let key_only: Vec<&Value> = native
        .iter()
        .copied()
        .filter(|r| {
            activity(r, "key_down_events") > 0.0
                && !["pointer_events", "click_events", "scroll_events", "foreground_transitions", "focus_transitions"]
                    .iter()
                    .any(|k| activity(r, k) > 0.0)
        })
        .collect();
    let pointer: Vec<&Value> = native
        .iter()
        .copied()
        .filter(|r| activity(r, "pointer_events") + activity(r, "scroll_events") > 0.0)
        .collect();
    let changes: Vec<&Value> =
        native.iter().copied().filter(|r| activity(r, "foreground_transitions") > 0.0).collect();
    let result_rows: Vec<&Value> = results_list.iter().collect();
    let mut matrix_out = summarize_rows(&result_rows);
    matrix_out["categories"] = matrix["categories"].clone();
    matrix_out["results"] = Value::Array(
        results_list
            .iter()
            .map(|r| json!({"id": r["id"], "name": r["name"], "ok": r["ok"], "duration_ms": r["duration_ms"], "error": r["error"]}))
            .collect(),
    );
    let output = json!({
        "matrix": matrix_out,
        "human": {
            "active_native": summarize_rows(&native),
            "active_browser": summarize_rows(&browser),
            "counts": counts,
            "phases": phases,
            "key_input_only": summarize_rows(&key_only),
            "pointer_or_scroll": summarize_rows(&pointer),
            "foreground_changed": summarize_rows(&changes),
        },
        "limitations": LIMITATIONS,
    });
    write_json(&root.join("analysis.json"), &output).map_err(|e| e.to_string())?;
    Ok(json!({
        "matrix": output["matrix"]["categories"],
        "human": {
            "native": output["human"]["active_native"],
            "browser": output["human"]["active_browser"],
            "key_input_only": output["human"]["key_input_only"],
            "counts": output["human"]["counts"],
        },
    }))
}
