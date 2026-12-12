use super::{Choice, Effect, Event, Outcome, Status, Transition};

fn request(event: Event, status: Status) -> Transition<'static> {
    Transition {
        status,
        event,
        now: 99,
        expires_at: 100,
        epoch: "ticket-epoch",
        active_epoch: "ticket-epoch",
        generation: 4,
        active_generation: 4,
        context_current: Some(true),
        scope_allowed: true,
        choice: Some(Choice::Once),
        granted_by: Some("same-grant"),
        revoke_grant_id: Some("same-grant"),
    }
}

fn outcome(status: Status, effect: Effect) -> Outcome {
    Outcome { status, effect }
}

#[test]
fn consume_requires_context_and_can_only_succeed_once() {
    let mut missing = request(Event::Consume, Status::Approved);
    missing.context_current = None;
    assert_eq!(
        missing.apply(),
        outcome(Status::Approved, Effect::CheckContext)
    );
    let mut untrusted = request(Event::Consume, Status::Approved);
    untrusted.context_current = Some(false);
    assert_eq!(untrusted.apply(), outcome(Status::Approved, Effect::None));

    let consumed = request(Event::Consume, Status::Approved).apply();
    assert_eq!(consumed, outcome(Status::Consumed, Effect::Consumed));
    assert_eq!(
        request(Event::Consume, consumed.status).apply(),
        outcome(Status::Consumed, Effect::None)
    );
    assert_eq!(
        request(Event::Consume, Status::Pending).apply(),
        outcome(Status::Invalidated, Effect::None)
    );
}

#[test]
fn deadline_is_inclusive_and_never_overwrites_a_terminal_state() {
    for (event, status) in [
        (Event::Expire, Status::Pending),
        (Event::Modal, Status::Pending),
        (Event::Queue, Status::Pending),
        (Event::Consume, Status::Approved),
        (Event::Consume, Status::Pending),
    ] {
        let mut input = request(event, status);
        input.now = input.expires_at;
        assert_eq!(input.apply(), outcome(Status::Expired, Effect::None));
    }
    for status in [
        Status::Denied,
        Status::Consumed,
        Status::Invalidated,
        Status::Expired,
    ] {
        let mut input = request(Event::Expire, status);
        input.now += 10;
        assert_eq!(input.apply(), outcome(status, Effect::None));
    }
}

#[test]
fn epoch_and_generation_distinguish_invalidated_queue_from_denied_modal() {
    let mut queued = request(Event::Queue, Status::Pending);
    queued.active_generation += 1;
    assert_eq!(queued.apply(), outcome(Status::Invalidated, Effect::None));
    let mut modal = request(Event::Modal, Status::Pending);
    modal.active_epoch = "new-epoch";
    assert_eq!(modal.apply(), outcome(Status::Denied, Effect::None));
    let mut approved = request(Event::Consume, Status::Approved);
    approved.active_generation += 1;
    assert_eq!(approved.apply(), outcome(Status::Approved, Effect::None));
}

#[test]
fn scope_and_human_choice_authorize_only_the_requested_effect() {
    assert_eq!(
        request(Event::Queue, Status::Pending).apply(),
        outcome(Status::Pending, Effect::ShowDialog)
    );
    let mut queued = request(Event::Queue, Status::Pending);
    queued.scope_allowed = false;
    assert_eq!(queued.apply(), outcome(Status::Invalidated, Effect::None));
    let mut modal = request(Event::Modal, Status::Pending);
    modal.scope_allowed = false; // One-time approval has no standing scope.
    assert_eq!(modal.apply(), outcome(Status::Approved, Effect::None));

    let mut site = request(Event::Modal, Status::Pending);
    site.choice = Some(Choice::Site);
    assert_eq!(site.apply(), outcome(Status::Approved, Effect::CreateGrant));
    let mut blocked = request(Event::Modal, Status::Pending);
    blocked.choice = Some(Choice::Site);
    blocked.scope_allowed = false;
    assert_eq!(blocked.apply(), outcome(Status::Denied, Effect::None));
    for choice in [None, Some(Choice::Deny)] {
        let mut cancelled = request(Event::Modal, Status::Pending);
        cancelled.choice = choice;
        assert_eq!(cancelled.apply(), outcome(Status::Denied, Effect::None));
    }
}

#[test]
fn revoked_stale_or_expired_standing_approvals_cannot_be_consumed_or_replaced() {
    assert_eq!(
        request(Event::StandingGrant, Status::Pending).apply(),
        outcome(Status::Approved, Effect::UseGrant)
    );
    let mut stale = request(Event::StandingGrant, Status::Pending);
    stale.active_generation += 1;
    assert_eq!(stale.apply(), outcome(Status::Pending, Effect::None));
    let mut expired = request(Event::StandingGrant, Status::Pending);
    expired.now = expired.expires_at;
    assert_eq!(expired.apply(), outcome(Status::Pending, Effect::None));

    for event in [Event::Revoke, Event::RevokeGrant] {
        let revoked = request(event, Status::Approved).apply();
        assert_eq!(revoked, outcome(Status::Invalidated, Effect::None));
        assert_eq!(
            request(Event::Consume, revoked.status).apply(),
            outcome(Status::Invalidated, Effect::None)
        );
    }
    assert_eq!(
        request(Event::RevokeGrant, Status::Pending).apply(),
        outcome(Status::Pending, Effect::None)
    );
    assert_eq!(
        request(Event::Revoke, Status::Pending).apply(),
        outcome(Status::Invalidated, Effect::None)
    );
    let mut other = request(Event::RevokeGrant, Status::Approved);
    other.revoke_grant_id = Some("other-grant");
    assert_eq!(other.apply(), outcome(Status::Approved, Effect::None));
    let mut missing = request(Event::RevokeGrant, Status::Approved);
    missing.granted_by = None;
    missing.revoke_grant_id = None;
    assert_eq!(missing.apply(), outcome(Status::Approved, Effect::None));
    assert_eq!(
        request(Event::RevokeGrant, Status::Consumed).apply(),
        outcome(Status::Consumed, Effect::None)
    );
}

#[test]
fn rust_operation_rejects_malformed_host_inputs() {
    let valid = serde_json::json!({
        "status": "pending", "event": "modal", "now": 99, "expiresAt": 100,
        "epoch": "e", "activeEpoch": "e", "generation": 4, "activeGeneration": 4,
        "contextCurrent": true, "choice": "once"
    });
    let reply = super::step(&valid).unwrap();
    assert_eq!(
        reply,
        serde_json::json!({"status": "approved", "effect": "none"})
    );
    for (field, malformed) in [
        ("status", serde_json::json!("unknown")),
        ("event", serde_json::json!("approve")),
        ("activeGeneration", serde_json::json!(-1)),
        ("contextCurrent", serde_json::json!("true")),
        ("choice", serde_json::json!(true)),
        ("now", serde_json::json!(99.5)),
    ] {
        let mut input = valid.clone();
        input[field] = malformed;
        assert!(super::step(&input).is_err(), "{field}");
    }
}
