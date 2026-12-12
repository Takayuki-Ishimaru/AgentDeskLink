use adl_engine_core::dispatch;
use serde_json::{Value, json};

fn call(request: Value) -> Value {
    serde_json::from_slice(&dispatch(&serde_json::to_vec(&request).unwrap()).unwrap()).unwrap()
}

fn task(count: usize) -> Value {
    call(
        json!({"op": "new_task", "now": 100, "plan":{"revisions":[1], "steps": vec![json!({"session":0}); count]}}),
    )
}

fn transition(state: Value, event: Value) -> Value {
    call(json!({"op": "task", "state": state, "event": event}))
}

#[test]
fn queued_and_running_cancellation_abort_the_controller_and_leave_unattempted_steps() {
    let queued = transition(
        task(2),
        json!({"kind": "inspect", "now": 200, "ttl": 50, "cancel": true}),
    );
    assert_eq!(queued["state"]["status"], "queued");
    assert_eq!(queued["cancel"], "controller");
    assert_eq!(queued["expired"], false);
    let cancelled = transition(
        queued["state"].clone(),
        json!({"kind": "failed", "aborted": true}),
    );
    assert_eq!(cancelled["state"]["status"], "cancelled");
    assert_eq!(cancelled["mark_unexecuted_from"], 0);

    let running = transition(task(3), json!({"kind": "start"}));
    let complete = transition(
        running["state"].clone(),
        json!({"kind": "step_completed", "revision": 2}),
    );
    assert_eq!(complete["step_index"], 0);
    let failure = transition(complete["state"].clone(), json!({"kind": "step_failed"}));
    assert_eq!(failure["step_index"], 1);
    let failed = transition(
        failure["state"].clone(),
        json!({"kind": "failed", "aborted": false}),
    );
    assert_eq!(failed["state"]["status"], "failed");
    assert_eq!(failed["mark_unexecuted_from"], 2);
    assert_eq!(failed["retained"], false);
}

#[test]
fn batch_instructions_carry_own_revisions_by_session_and_honor_explicit_overrides() {
    let state = call(json!({"op":"new_task","now":100,"plan":{
        "revisions":[10,20],"steps":[{"session":0},{"session":1,"expected_revision":19},{"session":0},{"session":1}]
    }}));
    let mut state = transition(state, json!({"kind":"start"}))["state"].clone();
    for (index, (expected, observed)) in [(10, 11), (19, 22), (11, 12), (22, 23)]
        .into_iter()
        .enumerate()
    {
        let instruction = call(json!({"op":"next_task_step","state":state,"aborted":false}));
        assert_eq!(
            instruction,
            json!({"kind":"run","step_index": index,"expected_revision":expected})
        );
        assert_eq!(
            call(json!({"op":"next_task_step","state":state,"aborted":true})),
            json!({"kind":"cancel"})
        );
        state = transition(state, json!({"kind":"step_completed","revision":observed}))["state"]
            .clone();
    }
    assert_eq!(
        call(json!({"op":"next_task_step","state":state,"aborted":true})),
        json!({"kind":"finish"})
    );
}

#[test]
fn held_writes_expose_a_resume_cursor_only_while_blocked_or_ready() {
    let running = transition(task(2), json!({"kind": "start"}));
    let blocked = transition(running["state"].clone(), json!({"kind": "blocked"}));
    assert_eq!(blocked["next_step_index"], 1);
    assert_eq!(blocked["mark_unexecuted_from"], 1);
    assert_eq!(blocked["retained"], true);
    let ready = transition(
        blocked["state"].clone(),
        json!({"kind": "approval", "sent": true, "now": 990}),
    );
    assert_eq!(ready["state"]["status"], "ready_to_resume");
    assert_eq!(ready["state"]["touched"], 990);
    assert_eq!(ready["next_step_index"], 1);
    let inspected = transition(
        ready["state"].clone(),
        json!({"kind": "inspect", "now": 1000, "ttl": 10, "cancel": true}),
    );
    assert_eq!(inspected["cancel"], "approval");
    assert_eq!(inspected["state"]["status"], "cancelled");
    assert_eq!(inspected["next_step_index"], Value::Null);
    let expired = transition(
        ready["state"].clone(),
        json!({"kind": "inspect", "now": 1001, "ttl": 10, "cancel": true}),
    );
    assert_eq!(expired["expired"], true);
    assert_eq!(expired["cancel"], Value::Null);
    let denied = transition(
        blocked["state"].clone(),
        json!({"kind": "approval", "sent": false, "now": 1000}),
    );
    assert_eq!(denied["state"]["status"], "failed");
    assert_eq!(denied["record_approval_error"], true);
    let denied_again = transition(
        denied["state"].clone(),
        json!({"kind": "approval", "sent": false, "now": 1001}),
    );
    assert_eq!(denied_again["state"]["touched"], 1000);
    assert_eq!(denied_again["record_approval_error"], false);
}

#[test]
fn a_last_step_approval_completes_without_a_resume_cursor() {
    let started = transition(task(1), json!({"kind": "start"}));
    let blocked = transition(started["state"].clone(), json!({"kind": "blocked"}));
    assert_eq!(blocked["next_step_index"], Value::Null);
    let approved = transition(
        blocked["state"].clone(),
        json!({"kind": "approval", "sent": true, "now": 120}),
    );
    assert_eq!(approved["state"]["status"], "completed");
    assert_eq!(approved["next_step_index"], Value::Null);
}

fn action(name: &str) -> Value {
    json!({"action": name, "browser": true, "include_diff_valid": true, "press_key": null,
        "url_valid": false, "value_is_string": true, "direction": null, "direction_present": false,
        "direction_truthy": false, "checked_valid": false, "point_present": false, "point_valid": false,
        "element_defined": false, "element_truthy": false, "expected_target_present": false,
        "expected_target_valid": true, "timeout_valid": true, "condition_present": false})
}

#[test]
fn action_validation_preserves_rule_precedence_and_surface_constraints() {
    let validate = |facts| call(json!({"op": "validate_action", "facts": facts}));
    let mut press = action("press");
    press["browser"] = json!(false);
    assert_eq!(validate(press.clone()), "unsupported_action");
    press["include_diff_valid"] = json!(false);
    assert_eq!(validate(press.clone()), "include_diff");
    assert_eq!(validate(action("press")), "value");
    assert_eq!(validate(action("navigate")), "url");
    assert_eq!(validate(action("check")), "checked");
    assert_eq!(validate(action("wait_for")), "condition");
    let mut point = action("click");
    point["point_present"] = json!(true);
    assert_eq!(validate(point.clone()), "point");
    point["point_valid"] = json!(true);
    assert_eq!(validate(point.clone()), Value::Null);
    point["element_truthy"] = json!(true);
    assert_eq!(validate(point), "point");
    let mut scroll = action("scroll");
    assert_eq!(validate(scroll.clone()), "direction");
    scroll["direction_present"] = json!(true);
    scroll["direction"] = json!("down");
    scroll["direction_truthy"] = json!(true);
    assert_eq!(validate(scroll.clone()), Value::Null);
    scroll["expected_target_present"] = json!(true);
    assert_eq!(validate(scroll.clone()), "expected_target");
    scroll["browser"] = json!(false);
    assert_eq!(validate(scroll), "element_id");
}
