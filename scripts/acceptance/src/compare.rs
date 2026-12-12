//! Compare providers on identical business tasks; report only measured fields, never infer them.

use crate::num;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

const ID_FIELDS: [&str; 4] = ["provider", "task_id", "fixture_id", "condition"];
const COUNT_FIELDS: [&str; 5] = ["input_tokens", "output_tokens", "retries", "interruptions", "interference_events"];
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
pub const USAGE: &str = "usage: adl-acceptance compare --input <JSON file>";

type Failure = String;

fn require_id(run: &Map<String, Value>, field: &str, at: &str) -> Result<String, Failure> {
    match run.get(field) {
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(s.clone()),
        _ => Err(format!("{at}: {field} must be a non-empty string")),
    }
}

fn require_duration(run: &Map<String, Value>, field: &str, at: &str) -> Result<Value, Failure> {
    match run.get(field) {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0) => Ok(run[field].clone()),
        _ => Err(format!("{at}: {field} must be a non-negative finite number")),
    }
}

fn safe_integer(value: &Value) -> Option<f64> {
    value.as_f64().filter(|f| f.fract() == 0.0 && f.abs() <= MAX_SAFE)
}

fn require_count(run: &Map<String, Value>, field: &str, at: &str) -> Result<f64, Failure> {
    match run.get(field).and_then(safe_integer) {
        Some(n) if n >= 0.0 => Ok(n),
        _ => Err(format!("{at}: {field} must be a non-negative integer")),
    }
}

#[derive(Clone)]
struct Run {
    strings: [String; 4], // provider, task_id, fixture_id, condition
    trial: f64,
    success: bool,
    elapsed: Value,
    counts: [Option<f64>; 5],
    recovery: Option<Value>,
}

impl Run {
    fn provider(&self) -> &str {
        &self.strings[0]
    }
    fn condition(&self) -> &str {
        &self.strings[3]
    }
    fn elapsed_f64(&self) -> f64 {
        self.elapsed.as_f64().unwrap_or(0.0)
    }
    fn scenario_key(&self) -> String {
        json!([self.strings[1], self.strings[2], self.strings[3], num(self.trial)]).to_string()
    }
    fn join_key(&self) -> String {
        let mut key: Vec<Value> = vec![json!(self.strings[0])];
        key.extend([json!(self.strings[1]), json!(self.strings[2]), json!(self.strings[3]), num(self.trial)]);
        Value::Array(key).to_string()
    }
    fn to_json(&self) -> Value {
        let mut out = Map::new();
        for (field, value) in ID_FIELDS.iter().zip(&self.strings) {
            out.insert((*field).into(), json!(value));
        }
        out.insert("trial".into(), num(self.trial));
        out.insert("success".into(), json!(self.success));
        out.insert("elapsed_ms".into(), self.elapsed.clone());
        for (field, value) in COUNT_FIELDS.iter().zip(&self.counts) {
            out.insert((*field).into(), value.map_or(Value::Null, num));
        }
        out.insert("recovery_ms".into(), self.recovery.clone().unwrap_or(Value::Null));
        Value::Object(out)
    }
}

fn sanitize(run: &Value, index: usize) -> Result<Run, Failure> {
    let at = format!("runs[{index}]");
    let Some(run) = run.as_object() else {
        return Err(format!("{at}: each run must be an object"));
    };
    let strings = [
        require_id(run, ID_FIELDS[0], &at)?,
        require_id(run, ID_FIELDS[1], &at)?,
        require_id(run, ID_FIELDS[2], &at)?,
        require_id(run, ID_FIELDS[3], &at)?,
    ];
    let trial = match run.get("trial") {
        None => 1.0,
        Some(v) => safe_integer(v)
            .filter(|n| *n >= 1.0)
            .ok_or_else(|| format!("{at}: trial must be a positive integer"))?,
    };
    let Some(Value::Bool(success)) = run.get("success") else {
        return Err(format!("{at}: success must be a boolean"));
    };
    let elapsed = require_duration(run, "elapsed_ms", &at)?;
    let mut counts = [None; 5];
    for (slot, field) in counts.iter_mut().zip(COUNT_FIELDS) {
        if run.get(field).is_some_and(|v| !v.is_null()) {
            *slot = Some(require_count(run, field, &at)?);
        }
    }
    let recovery = if run.get("recovery_ms").is_some_and(|v| !v.is_null()) {
        Some(require_duration(run, "recovery_ms", &at)?)
    } else {
        None
    };
    Ok(Run { strings, trial, success: *success, elapsed, counts, recovery })
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    let mid = sorted.len() >> 1;
    Some(if sorted.len() % 2 == 1 { sorted[mid] } else { sorted[mid - 1] / 2.0 + sorted[mid] / 2.0 })
}

fn aggregate(runs: &[&Run]) -> Result<Map<String, Value>, Failure> {
    let attempts = runs.len();
    let successes = runs.iter().filter(|r| r.success).count();
    let mut out = Map::new();
    out.insert("attempts".into(), json!(attempts));
    out.insert("successes".into(), json!(successes));
    out.insert("failures".into(), json!(attempts - successes));
    out.insert(
        "completion_rate".into(),
        if attempts == 0 { Value::Null } else { num(successes as f64 / attempts as f64) },
    );
    out.insert(
        "median_elapsed_ms".into(),
        median(&runs.iter().map(|r| r.elapsed_f64()).collect::<Vec<_>>()).map_or(Value::Null, num),
    );
    for (slot, field) in COUNT_FIELDS.iter().enumerate() {
        let key = if *field == "interference_events" {
            "total_interference_events".to_owned()
        } else {
            format!("total_{field}")
        };
        let total = if runs.iter().all(|r| r.counts[slot].is_some()) {
            let mut sum = 0.0;
            for run in runs {
                sum += run.counts[slot].unwrap_or(0.0);
                if sum > MAX_SAFE {
                    return Err(format!("total {field} exceeds the safe integer range"));
                }
            }
            num(sum)
        } else {
            Value::Null
        };
        out.insert(key, total);
    }
    let recovery = if runs.iter().all(|r| r.recovery.is_some()) {
        median(&runs.iter().map(|r| r.recovery.as_ref().and_then(Value::as_f64).unwrap_or(0.0)).collect::<Vec<_>>())
            .map_or(Value::Null, num)
    } else {
        Value::Null
    };
    out.insert("median_recovery_ms".into(), recovery);
    Ok(out)
}

pub fn compare_runs(runs: &Value) -> Result<Value, Failure> {
    let Some(list) = runs.as_array() else {
        return Err("runs must be an array".into());
    };
    if list.is_empty() {
        return Err("runs must contain at least one run".into());
    }
    let clean: Vec<Run> = list.iter().enumerate().map(|(i, r)| sanitize(r, i)).collect::<Result<_, _>>()?;
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (index, run) in clean.iter().enumerate() {
        let key = run.join_key();
        if let Some(first) = seen.get(&key) {
            return Err(format!("duplicate run: {key} (runs[{first}] and runs[{index}])"));
        }
        seen.insert(key, index);
    }
    let providers: Vec<String> = clean.iter().map(|r| r.provider().to_owned()).collect::<BTreeSet<_>>().into_iter().collect();
    let conditions: Vec<String> = clean.iter().map(|r| r.condition().to_owned()).collect::<BTreeSet<_>>().into_iter().collect();
    let scenario_set = |provider: &str, condition: &str| -> BTreeSet<String> {
        clean
            .iter()
            .filter(|r| r.provider() == provider && r.condition() == condition)
            .map(Run::scenario_key)
            .collect()
    };
    if providers.len() > 1 {
        for condition in &conditions {
            let reference = scenario_set(&providers[0], condition);
            for provider in &providers[1..] {
                let other = scenario_set(provider, condition);
                if other != reference {
                    return Err(format!(
                        "provider scenario sets differ for condition {}: {} has {}, {} has {}",
                        json!(condition),
                        providers[0],
                        reference.len(),
                        provider,
                        other.len()
                    ));
                }
            }
        }
    }
    let mut groups = Vec::new();
    for provider in &providers {
        for condition in &conditions {
            let own: Vec<&Run> =
                clean.iter().filter(|r| r.provider() == provider && r.condition() == condition).collect();
            if own.is_empty() {
                continue;
            }
            let mut group = Map::new();
            group.insert("provider".into(), json!(provider));
            group.insert("condition".into(), json!(condition));
            group.extend(aggregate(&own)?);
            groups.push(Value::Object(group));
        }
    }
    let scenarios: BTreeSet<String> = clean.iter().map(Run::scenario_key).collect();
    let mut ordered: Vec<&Run> = clean.iter().collect();
    ordered.sort_by_key(|r| r.join_key());
    Ok(json!({
        "schema_version": 1,
        "run_count": clean.len(),
        "providers": providers,
        "conditions": conditions,
        "scenarios": scenarios.iter().map(|k| serde_json::from_str::<Value>(k).expect("own JSON")).collect::<Vec<_>>(),
        "groups": groups,
        "runs": ordered.iter().map(|r| r.to_json()).collect::<Vec<_>>(),
    }))
}

/// `adl-acceptance compare --input <file>`: prints the comparison as JSON.
pub fn main(args: &[String]) -> Result<String, String> {
    let [flag, file] = args else {
        return Err(USAGE.into());
    };
    if flag != "--input" || file.starts_with("--") || file.is_empty() {
        return Err(USAGE.into());
    }
    let text = fs::read_to_string(file).map_err(|e| e.to_string())?;
    let parsed: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let out = compare_runs(&parsed)?;
    Ok(format!("{}\n", serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?))
}
