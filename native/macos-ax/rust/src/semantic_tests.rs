use super::*;
use serde_json::Value;

fn point(value: &Value) -> Point {
    let coords = value.as_array().unwrap();
    assert_eq!(coords.len(), 2);
    Point {
        x: coords[0].as_f64().unwrap(),
        y: coords[1].as_f64().unwrap(),
    }
}

fn pid(value: &Value) -> i32 {
    i32::try_from(value.as_i64().unwrap()).unwrap()
}

fn focus(value: &Value) -> u32 {
    match value.as_str().unwrap() {
        "known" => FOCUS_KNOWN,
        "transient" => FOCUS_TRANSIENT,
        "denied" => 2,
        name => panic!("unexpected focus label {name}"),
    }
}

fn record_many(history: &mut History, value: &Value) {
    if value.is_null() {
        return;
    }
    for event in value.as_array().unwrap() {
        history.record(
            pid(&event["source"]),
            (!event["point"].is_null()).then(|| point(&event["point"])),
            event["activation"].as_bool().unwrap(),
            event["at"].as_f64().unwrap(),
        );
    }
}

#[test]
fn replay_existing_semantic_guard_vectors() {
    let fixtures: Value =
        serde_json::from_str(include_str!("../../tests/semantic/cases.json")).unwrap();
    let fixtures = fixtures.as_array().unwrap();
    assert_eq!(fixtures.len(), 37);
    for fixture in fixtures {
        let mut history = History::default();
        history.set_healthy(fixture["healthy"].as_bool().unwrap());
        record_many(&mut history, &fixture["prior_events"]);
        let mut checkpoint = history.checkpoint(fixture["checkpoint"].as_f64().unwrap());
        let original = checkpoint;
        if fixture["epoch_reset"].as_bool() == Some(true) {
            history.set_healthy(false);
            history.set_healthy(true);
        }
        record_many(&mut history, &fixture["events"]);
        let change = Change {
            before_pid: pid(&fixture["before_pid"]),
            after_pid: pid(&fixture["after_pid"]),
            target: pid(&fixture["target"]),
            own: pid(&fixture["own"]),
            before_focus: focus(&fixture["before_focus"]),
            after_focus: focus(&fixture["after_focus"]),
            focus_equal: fixture["focus_equal"].as_bool().unwrap(),
            before_point: point(&fixture["before_point"]),
            after_point: point(&fixture["after_point"]),
            now: fixture["now"].as_f64().unwrap(),
        };
        let accepted = unsafe { adl_mac_semantic_accept(&history, &change, &mut checkpoint) };
        assert_eq!(
            accepted,
            fixture["expected"].as_bool().unwrap(),
            "{}",
            fixture["name"],
        );
        if accepted && change.before_point != change.after_point {
            assert!(
                checkpoint.sequence > original.sequence,
                "{}",
                fixture["name"]
            );
        } else {
            assert_eq!(checkpoint, original, "{}", fixture["name"]);
        }
    }
}

#[test]
fn snapshot_is_independent_of_later_events_and_monitor_resets() {
    let history = adl_mac_semantic_history_new();
    unsafe {
        adl_mac_semantic_history_set_healthy(history, true);
        let checkpoint = adl_mac_semantic_history_checkpoint(history, 10.0);
        let first_point = Point { x: 4.0, y: 1.0 };
        adl_mac_semantic_history_record(history, 0, true, first_point, false, 10.01);
        let snapshot = adl_mac_semantic_history_clone(history);
        adl_mac_semantic_history_set_healthy(history, false);
        adl_mac_semantic_history_set_healthy(history, true);
        adl_mac_semantic_history_record(history, 0, true, first_point, false, 10.02);
        assert_eq!(
            adl_mac_semantic_pointer_evidence(snapshot, first_point, checkpoint, 20, 30, 10.03),
            1
        );
        assert_eq!(
            adl_mac_semantic_pointer_evidence(history, first_point, checkpoint, 20, 30, 10.03),
            0
        );
        adl_mac_semantic_history_free(snapshot);
        adl_mac_semantic_history_free(history);
    }
}

#[test]
fn repeated_samples_consume_pointer_evidence_without_replaying_actions() {
    let mut history = History::default();
    history.set_healthy(true);
    let mut checkpoint = history.checkpoint(10.0);
    let mut current = Point::default();
    for i in 1..=1000 {
        let now = 10.0 + f64::from(i) * 0.01;
        let previous = current;
        if i % 10 < 7 {
            current.x += 1.0;
            history.record(0, Some(current), false, now - 0.001);
        }
        let change = Change {
            before_pid: 10,
            after_pid: 10,
            target: 20,
            own: 30,
            before_focus: FOCUS_KNOWN,
            after_focus: FOCUS_KNOWN,
            focus_equal: true,
            before_point: previous,
            after_point: current,
            now,
        };
        assert!(history.accept(&change, &mut checkpoint), "sample {i}");
        assert_eq!(
            history.pointer_evidence(current, checkpoint, 20, 30, now),
            None
        );
    }
}
