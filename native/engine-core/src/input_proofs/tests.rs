use super::*;
use serde_json::{Value, json};

fn request(session: &str, started_at: f64) -> Request {
    Request {
        session_id: session.into(),
        native_id: "native-1".into(),
        action: Action::Fill,
        revision: 3,
        target: Target {
            role: "textbox".into(),
            name: "Name".into(),
        },
        ttl_ms: 1,
        started_at,
    }
}

#[test]
fn proof_preserves_fractional_deadline_and_is_spent_only_by_its_session() {
    let mut store = Store::new(DEFAULT_MAX_PROOFS).unwrap();
    let started_at = 100.011_223_344_556_7;
    let issued = 100.123_456_789_123_4;
    let expires_at = started_at + 1.0;
    let ticket = store
        .issue(
            request("session", started_at),
            || issued,
            || "c_fixture".into(),
        )
        .unwrap();
    assert_eq!(ticket.expires_in_ms, expires_at - issued);
    let confirmation = ticket.confirmation_id.into();
    assert_eq!(
        store
            .consume(&"other".into(), &confirmation, || panic!(
                "missing lookup must not read clock"
            ))
            .unwrap_err(),
        Error::TargetNotFound
    );
    assert_eq!(
        store
            .consume(&"session".into(), &"wrong".into(), || issued)
            .unwrap_err(),
        Error::TargetNotFound
    );
    let proof = store
        .consume(&"session".into(), &confirmation, || expires_at - 0.000_01)
        .unwrap();
    assert_eq!(proof.expires_at_ms, expires_at);
    assert_eq!(proof.native_id.to_utf8().unwrap(), "native-1");
    assert_eq!(
        store
            .consume(&"session".into(), &confirmation, || issued)
            .unwrap_err(),
        Error::TargetNotFound
    );
}

#[test]
fn utf16_identity_and_unit_bounds_preserve_non_scalar_targets() {
    let mut store = Store::new(1).unwrap();
    let mut input = request("ignored", 100.0);
    let exact_session = Text::from_units(vec![0xd800]);
    input.session_id = exact_session.clone();
    input.native_id = Text::from_units(vec![0xd801]);
    input.target = Target {
        role: "😀".repeat(50).into(),
        name: Text::from_units(vec![0xdfff; MAX_NAME_LENGTH]),
    };
    store.issue(input, || 100.0, || "c_first".into()).unwrap();
    assert_eq!(
        store
            .consume(&"�".into(), &"c_first".into(), || 100.0)
            .unwrap_err(),
        Error::TargetNotFound
    );
    let proof = store
        .consume(&exact_session, &"c_first".into(), || 100.0)
        .unwrap();
    assert_eq!(proof.native_id.as_units(), [0xd801]);
    assert!(proof.native_id.to_utf8().is_err());
    assert_eq!(proof.target.name.as_units(), &[0xdfff; MAX_NAME_LENGTH]);
    let mut invalid = request("session", 100.0);
    invalid.target.role = "😀".repeat(51).into();
    assert_eq!(
        store
            .issue(
                invalid,
                || panic!("invalid requests must not read clock"),
                String::new
            )
            .unwrap_err(),
        Error::InvalidArgument
    );
}

#[test]
fn exact_expiration_is_checked_before_confirmation_equality() {
    let mut store = Store::new(1).unwrap();
    store
        .issue(request("session", 100.25), || 100.25, || "c_first".into())
        .unwrap();
    assert_eq!(
        store
            .consume(&"session".into(), &"different".into(), || 101.25)
            .unwrap_err(),
        Error::StaleState
    );
    assert_eq!(
        store
            .consume(&"session".into(), &"c_first".into(), || panic!(
                "expired entry must have been removed"
            ))
            .unwrap_err(),
        Error::TargetNotFound
    );
}

#[test]
fn quota_pruning_and_replacement_read_the_clock_in_original_order() {
    assert!(matches!(Store::new(0), Err(Error::InvalidArgument)));
    assert!(Store::new(MAX_SAFE_INTEGER).is_ok());
    let mut store = Store::new(1).unwrap();
    store
        .issue(request("old", 10.0), || 10.0, || "c_old".into())
        .unwrap();
    let mut times = [10.5, 11.0].into_iter();
    store
        .issue(
            request("new", 10.5),
            || times.next().unwrap(),
            || "c_new".into(),
        )
        .unwrap();
    assert!(times.next().is_none());
    assert_eq!(
        store
            .issue(
                request("other", 11.0),
                || 11.0,
                || panic!("at capacity must not mint")
            )
            .unwrap_err(),
        Error::ResourceLimit
    );
    store
        .issue(request("new", 11.0), || 11.0, || "c_latest".into())
        .unwrap();
    assert_eq!(
        store
            .consume(&"new".into(), &"c_new".into(), || 11.0)
            .unwrap_err(),
        Error::TargetNotFound
    );
    store.invalidate_session(&"new".into());
    assert_eq!(store.prune(50.0), 0);
    let mut reads = 0;
    let result = store.issue(
        request("late", 12.0),
        || {
            reads += 1;
            13.0
        },
        String::new,
    );
    assert_eq!(result.unwrap_err(), Error::StaleState);
    assert_eq!(reads, 1);
}

#[test]
fn wire_rejects_malformed_actions_and_keeps_store_instances_separate() {
    fn call(slot: &mut Option<Store>, input: Value) -> Value {
        let output = wire::run(slot, &serde_json::to_vec(&input).unwrap()).unwrap();
        serde_json::from_slice(&output).unwrap()
    }
    let mut first = None;
    let mut second = None;
    for slot in [&mut first, &mut second] {
        assert_eq!(
            call(slot, json!({"kind":"init", "max_proofs":1})),
            json!({"result":null})
        );
    }
    let mut body = json!({"session_id":[115], "native_id":[110], "action":"fill", "revision":1,
        "target":{"role":[114], "name":[55296]}, "ttl_ms":1, "started_at":[0,0]});
    assert_eq!(
        call(
            &mut first,
            json!({"kind":"issue","request":body,"now":[0,0],
        "prune_now":[0,0],"confirmation_id":"c_first"})
        ),
        json!({"result":{"confirmation_id":"c_first","expires_in_ms":[0x3ff0_0000u32,0]}})
    );
    assert_eq!(
        call(&mut first, json!({"kind":"has","session_id":[115]})),
        json!({"result":true})
    );
    assert_eq!(
        call(&mut second, json!({"kind":"has","session_id":[115]})),
        json!({"result":false})
    );
    body["action"] = json!("delete");
    assert_eq!(
        call(&mut first, json!({"kind":"validate","request":body})),
        json!({"error":"E_INVALID_ARGUMENT"})
    );
}
