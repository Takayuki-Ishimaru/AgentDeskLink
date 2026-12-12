//! Port of tests/compare-runs.test.mjs. Each test carries the original title in its doc comment.
//! Error patterns that were regular expressions are checked as substrings.

use adl_acceptance::compare::compare_runs;
use serde_json::{json, Value};
use std::{fs, process::Command};

fn run(over: Value) -> Value {
    let mut base = json!({
        "provider": "alpha", "task_id": "invoice-entry", "fixture_id": "fixture-01",
        "condition": "no_human", "success": true, "elapsed_ms": 1000,
    });
    for (key, value) in over.as_object().expect("override object") {
        base[key] = value.clone();
    }
    base
}

/// Repeated attempts of one scenario are distinct trials; the duplicate rule forbids repeats.
fn pair() -> Value {
    json!([
        run(json!({"trial": 1, "elapsed_ms": 100})),
        run(json!({"trial": 2, "elapsed_ms": 300})),
        run(json!({"provider": "beta", "trial": 1, "elapsed_ms": 500})),
        run(json!({"provider": "beta", "trial": 2, "elapsed_ms": 700})),
    ])
}

fn group<'a>(out: &'a Value, provider: &str, condition: &str) -> &'a Value {
    out["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["provider"] == provider && g["condition"] == condition)
        .unwrap()
}

fn refused(input: Value, expected: &str) {
    let error = compare_runs(&input).expect_err(expected);
    assert!(error.contains(expected), "{error:?} should contain {expected:?}");
}

/// matched providers compare on identical scenario sets
#[test]
fn matched_providers_compare_on_identical_scenario_sets() {
    let out = compare_runs(&pair()).unwrap();
    assert_eq!(out["providers"], json!(["alpha", "beta"]));
    assert_eq!(out["conditions"], json!(["no_human"]));
    assert_eq!(out["run_count"], 4);
    assert_eq!(
        out["scenarios"],
        json!([["invoice-entry", "fixture-01", "no_human", 1], ["invoice-entry", "fixture-01", "no_human", 2]])
    );
    assert_eq!(
        *group(&out, "alpha", "no_human"),
        json!({
            "provider": "alpha", "condition": "no_human", "attempts": 2, "successes": 2, "failures": 0,
            "completion_rate": 1, "median_elapsed_ms": 200, "total_input_tokens": null,
            "total_output_tokens": null, "total_retries": null, "total_interruptions": null,
            "total_interference_events": null, "median_recovery_ms": null,
        })
    );
    assert_eq!(group(&out, "beta", "no_human")["median_elapsed_ms"], 600);
}

/// provider scenario sets must match per condition
#[test]
fn provider_scenario_sets_must_match_per_condition() {
    refused(json!([run(json!({})), run(json!({"provider": "beta", "trial": 2}))]), "scenario sets differ");
    refused(json!([run(json!({})), run(json!({"provider": "beta", "task_id": "other"}))]), "scenario sets differ");
    refused(
        json!([run(json!({})), run(json!({"provider": "beta", "fixture_id": "fixture-02"}))]),
        "scenario sets differ",
    );
    let out = compare_runs(&json!([
        run(json!({})), run(json!({"provider": "beta"})), run(json!({"trial": 2})),
        run(json!({"provider": "beta", "trial": 2})),
    ]))
    .unwrap();
    assert_eq!(out["scenarios"].as_array().unwrap().len(), 2);
    assert_eq!(group(&out, "beta", "no_human")["attempts"], 2);
}

/// usage totals stay null unless supplied for every run in the group
#[test]
fn usage_totals_stay_null_unless_supplied_for_every_run_in_the_group() {
    let zero = json!({"retries": 0, "interruptions": 0, "interference_events": 0});
    let with = |over: Value| {
        let mut row = run(over);
        for (k, v) in zero.as_object().unwrap() {
            if row.get(k).is_none() {
                row[k] = v.clone();
            }
        }
        row
    };
    let out = compare_runs(&json!([
        with(json!({"trial": 1, "input_tokens": 10, "output_tokens": 5})),
        with(json!({"trial": 2, "input_tokens": 20, "output_tokens": 5, "retries": 1, "interference_events": 4})),
        with(json!({"provider": "beta", "trial": 1, "input_tokens": 1, "output_tokens": 1})),
        with(json!({"provider": "beta", "trial": 2, "output_tokens": 1})),
    ]))
    .unwrap();
    let alpha = group(&out, "alpha", "no_human");
    assert_eq!(alpha["total_input_tokens"], 30);
    assert_eq!(alpha["total_output_tokens"], 10);
    assert_eq!(alpha["total_retries"], 1);
    assert_eq!(alpha["total_interference_events"], 4);
    assert_eq!(alpha["total_interruptions"], 0);
    assert_eq!(alpha["median_recovery_ms"], Value::Null);
    assert_eq!(group(&out, "beta", "no_human")["total_input_tokens"], Value::Null);
}

/// median recovery needs recovery_ms on every run
#[test]
fn median_recovery_needs_recovery_ms_on_every_run() {
    let measured = compare_runs(&json!([
        run(json!({"trial": 1, "recovery_ms": 100})),
        run(json!({"trial": 2, "recovery_ms": 300})),
        run(json!({"provider": "beta", "trial": 1, "recovery_ms": 50})),
        run(json!({"provider": "beta", "trial": 2, "recovery_ms": 50})),
    ]))
    .unwrap();
    assert_eq!(group(&measured, "alpha", "no_human")["median_recovery_ms"], 200);
    assert_eq!(group(&measured, "beta", "no_human")["median_recovery_ms"], 50);
    let partial = compare_runs(&json!([run(json!({"trial": 1, "recovery_ms": 100})), run(json!({"trial": 2}))])).unwrap();
    assert_eq!(group(&partial, "alpha", "no_human")["median_recovery_ms"], Value::Null);
}

/// completion_rate divides successes by all attempts including failures
#[test]
fn completion_rate_divides_successes_by_all_attempts_including_failures() {
    let rows: Vec<Value> = [true, false, false, true, false, true]
        .iter()
        .enumerate()
        .map(|(i, ok)| run(json!({"trial": i + 1, "success": ok})))
        .collect();
    let out = compare_runs(&Value::Array(rows)).unwrap();
    let g = group(&out, "alpha", "no_human");
    assert_eq!(g["attempts"], 6);
    assert_eq!(g["successes"], 3);
    assert_eq!(g["failures"], 3);
    assert_eq!(g["completion_rate"], 0.5);
}

/// conditions are aggregated separately
#[test]
fn conditions_are_aggregated_separately() {
    let out = compare_runs(&json!([
        run(json!({"condition": "no_human", "elapsed_ms": 100})),
        run(json!({"condition": "human_typing", "elapsed_ms": 900, "interference_events": 3})),
        run(json!({"provider": "beta", "condition": "no_human", "elapsed_ms": 200})),
        run(json!({"provider": "beta", "condition": "human_typing", "elapsed_ms": 1100, "interference_events": 5})),
    ]))
    .unwrap();
    assert_eq!(out["conditions"], json!(["human_typing", "no_human"]));
    let rows: Vec<Value> = out["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| json!([g["provider"], g["condition"], g["median_elapsed_ms"], g["total_interference_events"]]))
        .collect();
    assert_eq!(
        rows,
        vec![
            json!(["alpha", "human_typing", 900, 3]),
            json!(["alpha", "no_human", 100, null]),
            json!(["beta", "human_typing", 1100, 5]),
            json!(["beta", "no_human", 200, null]),
        ]
    );
    refused(
        json!([run(json!({"condition": "no_human"})), run(json!({"provider": "beta", "condition": "human_typing"}))]),
        "scenario sets differ for condition \"human_typing\"",
    );
}

/// duplicate scenario keys are refused
#[test]
fn duplicate_scenario_keys_are_refused() {
    refused(json!([run(json!({})), run(json!({"elapsed_ms": 2}))]), "duplicate run");
    refused(json!([run(json!({})), run(json!({"trial": 1}))]), "duplicate run");
    refused(json!([run(json!({"trial": 2})), run(json!({"trial": 2, "elapsed_ms": 1}))]), "duplicate run");
    assert!(compare_runs(&json!([run(json!({"trial": 1})), run(json!({"trial": 2}))])).is_ok());
}

/// invalid run data is refused
#[test]
fn invalid_run_data_is_refused() {
    // JSON has no NaN or Infinity: they arrive as null (or as strings) and are refused the same way.
    let duration = "elapsed_ms must be a non-negative finite number";
    let cases: Vec<(Value, &str)> = vec![
        (Value::Null, "must be an array"),
        (json!([]), "at least one run"),
        (json!([null]), "must be an object"),
        (json!([[]]), "must be an object"),
        (json!([run(json!({"provider": ""}))]), "provider must be a non-empty string"),
        (json!([run(json!({"task_id": "   "}))]), "task_id must be a non-empty string"),
        (json!([run(json!({"fixture_id": 7}))]), "fixture_id must be a non-empty string"),
        (json!([run(json!({"condition": null}))]), "condition must be a non-empty string"),
        (json!([run(json!({"success": "true"}))]), "success must be a boolean"),
        (json!([run(json!({"elapsed_ms": "100"}))]), duration),
        (json!([run(json!({"elapsed_ms": null}))]), duration),
        (json!([run(json!({"elapsed_ms": -1}))]), duration),
        (json!([run(json!({"trial": 0}))]), "trial must be a positive integer"),
        (json!([run(json!({"trial": 1.5}))]), "trial must be a positive integer"),
        (json!([run(json!({"trial": "1"}))]), "trial must be a positive integer"),
        (json!([run(json!({"input_tokens": -1}))]), "input_tokens must be a non-negative integer"),
        (json!([run(json!({"input_tokens": 1.5}))]), "input_tokens must be a non-negative integer"),
        (json!([run(json!({"output_tokens": "5"}))]), "output_tokens must be a non-negative integer"),
        (json!([run(json!({"retries": "NaN"}))]), "retries must be a non-negative integer"),
        (json!([run(json!({"interruptions": {}}))]), "interruptions must be a non-negative integer"),
        (json!([run(json!({"interference_events": -0.5}))]), "interference_events must be a non-negative integer"),
        (json!([run(json!({"recovery_ms": -0.1}))]), "recovery_ms must be a non-negative finite number"),
        (json!([run(json!({"recovery_ms": "NaN"}))]), "recovery_ms must be a non-negative finite number"),
        (json!([run(json!({"trial": 1})), run(json!({"provider": "beta", "trial": 2}))]), "scenario sets differ"),
    ];
    for (input, expected) in cases {
        refused(input, expected);
    }
    assert!(compare_runs(&json!([run(json!({"elapsed_ms": 0, "recovery_ms": 0, "input_tokens": 0}))])).is_ok());
}

/// unsafe counts and totals are refused and large finite durations remain finite
#[test]
fn unsafe_counts_and_totals_are_refused_and_large_finite_durations_remain_finite() {
    refused(json!([run(json!({"input_tokens": 9_007_199_254_740_992u64}))]), "non-negative integer");
    refused(
        json!([
            run(json!({"trial": 1, "input_tokens": 9_007_199_254_740_991u64})),
            run(json!({"trial": 2, "input_tokens": 1})),
        ]),
        "safe integer range",
    );
    let out = compare_runs(&json!([run(json!({"trial": 1, "elapsed_ms": 1e308})), run(json!({"trial": 2, "elapsed_ms": 1e308}))]))
        .unwrap();
    assert_eq!(out["groups"][0]["median_elapsed_ms"], json!(1e308));
}

/// output records carry only known fields
#[test]
fn output_records_carry_only_known_fields() {
    let out = compare_runs(&json!([run(json!({"note": "free text", "provider_version": "9.9", "elapsed_ms": 5}))])).unwrap();
    let mut keys: Vec<&String> = out["runs"][0].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "condition", "elapsed_ms", "fixture_id", "input_tokens", "interference_events", "interruptions",
            "output_tokens", "provider", "recovery_ms", "retries", "success", "task_id", "trial",
        ]
    );
    assert!(out["runs"][0].get("note").is_none());
    assert!(out["runs"][0].get("provider_version").is_none());
}

/// ordering is deterministic for equal inputs
#[test]
fn ordering_is_deterministic_for_equal_inputs() {
    let base = vec![
        run(json!({"provider": "beta", "condition": "human_typing", "trial": 2, "elapsed_ms": 40})),
        run(json!({"provider": "beta", "elapsed_ms": 30})),
        run(json!({"provider": "alpha", "condition": "human_typing", "trial": 2, "elapsed_ms": 40})),
        run(json!({"elapsed_ms": 10})),
        run(json!({"provider": "alpha", "task_id": "other-task", "elapsed_ms": 20})),
        run(json!({"provider": "beta", "task_id": "other-task", "elapsed_ms": 20})),
    ];
    let first = serde_json::to_string(&compare_runs(&Value::Array(base.clone())).unwrap()).unwrap();
    let reversed: Vec<Value> = base.iter().rev().cloned().collect();
    assert_eq!(serde_json::to_string(&compare_runs(&Value::Array(reversed)).unwrap()).unwrap(), first);
    assert_eq!(serde_json::to_string(&compare_runs(&Value::Array(base.clone())).unwrap()).unwrap(), first);
    let out: Value = serde_json::from_str(&first).unwrap();
    let run_keys: Vec<String> = out["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| json!([r["provider"], r["task_id"], r["condition"], r["trial"]]).to_string())
        .collect();
    let mut sorted = run_keys.clone();
    sorted.sort();
    assert_eq!(run_keys, sorted);
    let group_keys: Vec<String> = out["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| format!("{}:{}", g["provider"].as_str().unwrap(), g["condition"].as_str().unwrap()))
        .collect();
    let mut sorted = group_keys.clone();
    sorted.sort();
    assert_eq!(group_keys, sorted);
}

fn cli(args: &[&std::ffi::OsStr]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_adl-acceptance")).arg("compare").args(args).output().unwrap()
}

/// CLI reads a fixture file and prints the comparison as JSON
#[test]
fn cli_reads_a_fixture_file_and_prints_the_comparison_as_json() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("runs.json");
    fs::write(&file, pair().to_string()).unwrap();
    let res = cli(&["--input".as_ref(), file.as_os_str()]);
    assert!(res.status.success(), "{}", String::from_utf8_lossy(&res.stderr));
    let out: Value = serde_json::from_slice(&res.stdout).unwrap();
    assert_eq!(out["providers"], json!(["alpha", "beta"]));
    assert_eq!(out["run_count"], 4);
}

/// CLI exits non-zero for invalid JSON, invalid runs and missing --input
#[test]
fn cli_exits_non_zero_for_invalid_json_invalid_runs_and_missing_input() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, body: &str| {
        let file = dir.path().join(name);
        fs::write(&file, body).unwrap();
        file
    };
    let broken = write("broken.json", "{not json");
    let res = cli(&["--input".as_ref(), broken.as_os_str()]);
    assert!(!res.status.success());
    assert!(!res.stderr.is_empty());
    let object = write("object.json", &json!({"provider": "alpha"}).to_string());
    let res = cli(&["--input".as_ref(), object.as_os_str()]);
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("must be an array"));
    let res = cli(&[]);
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("usage"));
    let runs = write("runs.json", &pair().to_string());
    let res = cli(&["--input".as_ref(), runs.as_os_str(), "--ignored".as_ref()]);
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("usage"));
}

/// importing the module has no side effects
///
/// A Rust library has no import-time effects; the equivalent guarantee is that calling the
/// library entry point is pure (no output, no files, same result twice) and the library
/// exposes both the function and the command-line entry.
#[test]
fn importing_the_module_has_no_side_effects() {
    let first = compare_runs(&pair()).unwrap();
    assert_eq!(compare_runs(&pair()).unwrap(), first);
    let _entry: fn(&[String]) -> Result<String, String> = adl_acceptance::compare::main;
}
