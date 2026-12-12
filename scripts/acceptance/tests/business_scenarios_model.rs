//! Port of tests/business-scenarios-model.test.mjs. Each test carries the original title.

use adl_acceptance::{
    deep_equal,
    model::{create_business_state, run_workflow, BusinessApp, State},
    scenarios::scenarios,
    web_fixture::WebFixture,
};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpStream,
    time::Duration,
};

/// the frozen acceptance matrix contains 30 distinct cases and ten per surface category
#[test]
fn the_frozen_acceptance_matrix_contains_30_distinct_cases_and_ten_per_surface_category() {
    let all = scenarios();
    assert_eq!(all.len(), 30);
    let mut ids: Vec<&str> = all.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 30);
    for category in ["browser", "native", "cross"] {
        assert_eq!(all.iter().filter(|s| s.category == category).count(), 10);
    }
    for scenario in all {
        for (i, stage) in scenario.stages.iter().enumerate() {
            for input in stage.inputs.values().filter(|v| v.is_object()) {
                let from = &input["from_result"];
                let earlier = from["stage"].as_u64().unwrap() as usize;
                assert!(earlier < i);
                assert!(scenario.stages[earlier].expected.get(from["key"].as_str().unwrap()).is_some());
            }
        }
    }
}

fn oracle(id: &str) {
    let scenario = scenarios().iter().find(|s| s.id == id).expect("scenario exists");
    let mut app = BusinessApp::new();
    app.reset(&scenario.id).unwrap();
    let mut results: Vec<Value> = Vec::new();
    for (index, stage) in scenario.stages.iter().enumerate() {
        let inputs: serde_json::Map<String, Value> = stage
            .inputs
            .iter()
            .map(|(key, value)| {
                let resolved = if value.is_object() {
                    let from = &value["from_result"];
                    let earlier = &results[from["stage"].as_u64().unwrap() as usize][from["key"].as_str().unwrap()];
                    json!(earlier.to_string().trim_matches('"'))
                } else {
                    value.clone()
                };
                (key.clone(), resolved)
            })
            .collect();
        let result = app.execute(&scenario.id, index as i64, &Value::Object(inputs));
        assert!(
            deep_equal(&result, &stage.expected),
            "{} stage {index}: {result} != {}",
            scenario.id,
            stage.expected
        );
        results.push(result);
    }
}

/// business model oracle ${scenario.id}: ${scenario.name}  (one test per scenario)
macro_rules! oracle_tests {
    ($($name:ident => $id:literal),* $(,)?) => {
        $(#[test] fn $name() { oracle($id); })*
        const ORACLE_IDS: &[&str] = &[$($id),*];
    };
}
oracle_tests! {
    business_model_oracle_b01 => "B01", business_model_oracle_b02 => "B02", business_model_oracle_b03 => "B03",
    business_model_oracle_b04 => "B04", business_model_oracle_b05 => "B05", business_model_oracle_b06 => "B06",
    business_model_oracle_b07 => "B07", business_model_oracle_b08 => "B08", business_model_oracle_b09 => "B09",
    business_model_oracle_b10 => "B10", business_model_oracle_n11 => "N11", business_model_oracle_n12 => "N12",
    business_model_oracle_n13 => "N13", business_model_oracle_n14 => "N14", business_model_oracle_n15 => "N15",
    business_model_oracle_n16 => "N16", business_model_oracle_n17 => "N17", business_model_oracle_n18 => "N18",
    business_model_oracle_n19 => "N19", business_model_oracle_n20 => "N20", business_model_oracle_x21 => "X21",
    business_model_oracle_x22 => "X22", business_model_oracle_x23 => "X23", business_model_oracle_x24 => "X24",
    business_model_oracle_x25 => "X25", business_model_oracle_x26 => "X26", business_model_oracle_x27 => "X27",
    business_model_oracle_x28 => "X28", business_model_oracle_x29 => "X29", business_model_oracle_x30 => "X30",
}

/// Guards the list above: every scenario in the matrix has exactly one oracle test.
#[test]
fn every_scenario_has_an_oracle_test() {
    let ids: Vec<&str> = scenarios().iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ORACLE_IDS);
}

/// business calculations generalize and rejected inventory/duplicate operations preserve state
#[test]
fn business_calculations_generalize_and_rejected_inventory_duplicate_operations_preserve_state() {
    let mut state = create_business_state();
    fn go(state: &mut State, workflow: &str, inputs: Value) -> Value {
        run_workflow(state, workflow, &inputs)
    }
    assert_eq!(
        go(&mut state, "quote", json!({"quantity": "3", "unit": "1999", "discount_pct": "7"})),
        json!({"subtotal": 5997, "discount": 420, "total": 5577})
    );
    assert_eq!(
        go(&mut state, "invoice", json!({"quantity": "2", "unit": "333", "tax_pct": "10"})),
        json!({"net": 666, "tax": 67, "total": 733})
    );
    assert_eq!(go(&mut state, "timesheet", json!({"hours": "0.5", "rate": "1999"})), json!({"hours": 0.5, "pay": 1000}));
    let before = state.clone();
    assert_eq!(go(&mut state, "reserve", json!({"item": "SKU-A", "quantity": "11"})), json!({"error": "insufficient_stock"}));
    assert_eq!(state, before);
    assert_eq!(
        go(&mut state, "reserve", json!({"item": "SKU-A", "quantity": "10"})),
        json!({"item": "SKU-A", "reserved": 10, "remaining": 0})
    );
    assert_eq!(
        go(&mut state, "expense_register", json!({"reference": "NEW-1", "amount": "450"})),
        json!({"registered": true, "reference": "NEW-1", "amount": 450})
    );
    let registered = state.clone();
    assert_eq!(
        go(&mut state, "expense_register", json!({"reference": "NEW-1", "amount": "999"})),
        json!({"error": "duplicate_reference"})
    );
    assert_eq!(state, registered);
    assert_eq!(go(&mut state, "order_lookup", json!({"order": "MISSING"})), json!({"error": "not_found"}));
    assert_eq!(go(&mut state, "shipping", json!({"weight_g": "1", "zone": "Other"})), json!({"error": "invalid_zone"}));
    assert_eq!(
        go(&mut state, "shipping", json!({"weight_g": "1", "zone": "toString"})),
        json!({"error": "invalid_zone"})
    );
    assert_eq!(go(&mut state, "toString", json!({})), json!({"error": "unknown_workflow"}));
    for value in ["NaN", "Infinity", "1e99", "-1", "0"] {
        assert_eq!(
            go(&mut state, "reserve", json!({"item": "SKU-A", "quantity": value})),
            json!({"error": "invalid_quantity"}),
            "{value}"
        );
    }
}

fn http(origin: &str, request: &str) -> (u16, String) {
    let address = origin.trim_start_matches("http://");
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text.split(' ').nth(1).unwrap().parse().unwrap();
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_owned()).unwrap_or_default();
    (status, body)
}

fn get(origin: &str, path: &str) -> (u16, String) {
    http(origin, &format!("GET {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n"))
}

/// web fixture serves an actual form and routes submitted data through the business model
#[test]
fn web_fixture_serves_an_actual_form_and_routes_submitted_data_through_the_business_model() {
    let app = BusinessApp::shared();
    let web = WebFixture::start(app).unwrap();
    let (status, html) = get(&web.origin, "/case/B04/0");
    assert_eq!(status, 200);
    assert!(html.contains("quantity"));
    assert!(html.contains("Run workflow"));
    let (_, transfer) = get(&web.origin, "/case/X25/1");
    assert!(transfer.contains("aria-label=\"due\""));
    assert!(transfer.contains("aria-label=\"paid\""));
    let body = json!({"case_id": "B04", "stage": 0, "inputs": {"quantity": "4", "unit": "1250", "discount_pct": "10"}})
        .to_string();
    let (status, reply) = http(
        &web.origin,
        &format!(
            "POST /api/execute HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ),
    );
    assert_eq!(status, 200);
    assert_eq!(serde_json::from_str::<Value>(&reply).unwrap(), json!({"subtotal": 5000, "discount": 500, "total": 4500}));
    assert_eq!(get(&web.origin, "/api/execute").0, 405);
    assert_eq!(get(&web.origin, "/case/UNKNOWN/0").0, 404);
}

/// resetting a different case cannot reset an earlier case inventory
#[test]
fn resetting_a_different_case_cannot_reset_an_earlier_case_inventory() {
    let mut app = BusinessApp::new();
    let take = json!({"item": "SKU-A", "quantity": "3"});
    app.reset("B03").unwrap();
    assert_eq!(app.execute("B03", 0, &take)["remaining"], 7);
    app.reset("N13").unwrap();
    assert_eq!(app.execute("B03", 0, &take)["remaining"], 4);
}
