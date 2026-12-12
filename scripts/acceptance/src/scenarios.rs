//! The frozen 30-scenario matrix, loaded from `benchmarks/acceptance/scenarios.json`.

use serde_json::{Map, Value};
use std::sync::OnceLock;

const SOURCE: &str = include_str!("../../../benchmarks/acceptance/scenarios.json");

#[derive(Clone, Debug, PartialEq)]
pub struct Stage {
    pub surface: String,
    pub workflow: String,
    /// String values, or `{"from_result": {"stage": n, "key": k}}` references to an earlier stage.
    pub inputs: Map<String, Value>,
    pub expected: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scenario {
    pub id: String,
    pub name: String,
    pub category: String,
    pub stages: Vec<Stage>,
}

impl Stage {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "surface": self.surface, "workflow": self.workflow,
            "inputs": self.inputs, "expected": self.expected,
        })
    }
}

impl Scenario {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id, "name": self.name, "category": self.category,
            "stages": self.stages.iter().map(Stage::to_json).collect::<Vec<_>>(),
        })
    }
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_else(|| panic!("scenarios.json: {key} must be a string")).to_owned()
}

fn parse() -> (Vec<Scenario>, Value) {
    let root: Value = serde_json::from_str(SOURCE).expect("scenarios.json is valid JSON");
    let scenarios = root["scenarios"]
        .as_array()
        .expect("scenarios.json: scenarios must be an array")
        .iter()
        .map(|scenario| Scenario {
            id: text(scenario, "id"),
            name: text(scenario, "name"),
            category: text(scenario, "category"),
            stages: scenario["stages"]
                .as_array()
                .expect("stages must be an array")
                .iter()
                .map(|stage| Stage {
                    surface: text(stage, "surface"),
                    workflow: text(stage, "workflow"),
                    inputs: stage["inputs"].as_object().expect("inputs must be an object").clone(),
                    expected: stage["expected"].clone(),
                })
                .collect(),
        })
        .collect();
    (scenarios, root["seed"].clone())
}

fn loaded() -> &'static (Vec<Scenario>, Value) {
    static CELL: OnceLock<(Vec<Scenario>, Value)> = OnceLock::new();
    CELL.get_or_init(parse)
}

pub fn scenarios() -> &'static [Scenario] {
    &loaded().0
}

pub fn seed() -> &'static Value {
    &loaded().1
}

pub fn find(id: &str) -> Option<&'static Scenario> {
    scenarios().iter().find(|scenario| scenario.id == id)
}

/// The scenario JSON as published next to the results (`scenarios.json` in the output directory).
pub fn source_json() -> Value {
    serde_json::from_str::<Value>(SOURCE).expect("valid")["scenarios"].clone()
}
