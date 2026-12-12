use super::*;

const EPOCH: &str = "99999999-9999-4999-8999-999999999999";
const SERVER: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const ORIGIN: &str = "https://destination.example";

fn id(index: usize) -> String {
    format!("00000000-0000-4000-8000-{index:012x}")
}

fn grant(index: usize, server: &str, origin: &str, created: i64) -> Value {
    json!({
        "id": id(index), "serverId": server, "origin": origin, "createdAt": created,
        "expiresAt": created + TTL_MS, "generation": 4, "epoch": EPOCH, "uses": 1
    })
}

fn ticket(server: &str, destination: &str) -> Value {
    json!({
        "serverId": server,
        "summary": {
            "action": "send_request", "origin": "https://page.example",
            "surface": "browser", "risk": "consequential",
            "grant": {"origin": destination, "scope": "site_writes"}
        }
    })
}

fn request(event: &str, grants: Vec<Value>, now: i64) -> Value {
    json!({ "event": event, "grants": grants, "epoch": EPOCH, "generation": 4, "now": now })
}

fn step(request: &Value) -> Reply {
    evaluate(request, request["event"].as_str().unwrap(), request["grants"].as_array().unwrap())
        .ok_or_else(|| "invalid test event".to_owned())
}

#[test]
fn applies_only_to_the_exact_server_and_destination_and_increments_use() {
    let mut input = request("use", vec![grant(1, SERVER, ORIGIN, 0)], 60_000);
    input["ticket"] = ticket(SERVER, ORIGIN);
    assert_eq!(
        step(&input).unwrap(),
        json!({"id": id(1), "uses": 2, "minutesLeft": 29})
    );
    input["grants"][0]["uses"] = json!(2);
    input["now"] = json!(TTL_MS - 1);
    assert_eq!(
        step(&input).unwrap(),
        json!({"id": id(1), "uses": 3, "minutesLeft": 1})
    );
    let mut other_server = input.clone();
    other_server["ticket"]["serverId"] = json!(SERVER.to_uppercase());
    let mut other_destination = input.clone();
    other_destination["ticket"]["summary"]["grant"]["origin"] = json!("https://page.example");
    let mut expired = input.clone();
    expired["now"] = json!(TTL_MS);
    let mut old_generation = input.clone();
    old_generation["generation"] = json!(5);
    let mut stale_epoch = input.clone();
    stale_epoch["epoch"] = json!(id(7));
    for changed in [
        other_server,
        other_destination,
        expired,
        old_generation,
        stale_epoch,
    ] {
        assert_eq!(step(&changed).unwrap(), Value::Null);
    }
}

#[test]
fn previous_summary_exclusions_cannot_use_a_grant() {
    let mut input = request("use", vec![grant(1, SERVER, ORIGIN, 0)], 100);
    input["ticket"] = ticket(SERVER, ORIGIN);
    for (field, value) in [
        ("surface", json!("desktop")),
        ("risk", json!("credential")),
        ("value", json!({"kind": "secret"})),
        ("action", json!("fill")),
        ("grant", json!({"scope": "other", "origin": ORIGIN})),
        ("grant", Value::Null),
    ] {
        let mut denied = input.clone();
        denied["ticket"]["summary"][field] = value;
        assert_eq!(step(&denied).unwrap(), Value::Null, "{field}");
    }
    for action in ["click", "press", "send_request"] {
        input["ticket"]["summary"]["action"] = json!(action);
        assert_eq!(step(&input).unwrap()["id"], id(1));
    }
}

#[test]
fn pruning_blocks_changed_scope_context_generation_and_elapsed_expiry() {
    let mut old = grant(2, SERVER, ORIGIN, 100);
    old["generation"] = json!(3);
    let mut stale_epoch = grant(5, SERVER, ORIGIN, 100);
    stale_epoch["epoch"] = json!(id(42));
    let mut input = request(
        "prune",
        vec![
            grant(1, SERVER, ORIGIN, 0),
            old,
            grant(3, SERVER, "https://removed.example", 100),
            grant(4, SERVER, ORIGIN, 100),
            stale_epoch,
        ],
        TTL_MS,
    );
    input["allowedOrigins"] = json!([ORIGIN]);
    input["current"] = json!(true);
    assert_eq!(step(&input).unwrap(), json!([id(1), id(2), id(3), id(5)]));
    input["current"] = json!(false);
    assert_eq!(
        step(&input).unwrap(),
        json!([id(1), id(2), id(3), id(4), id(5)])
    );
}

#[test]
fn creation_replaces_only_the_same_scope_before_evicting_the_oldest() {
    let entries: Vec<_> = (1..=MAX_GRANTS)
        .rev()
        .map(|i| grant(i, &id(i), ORIGIN, 0))
        .collect();
    let mut input = request("create", entries, 5);
    input["ticket"] = ticket(SERVER, ORIGIN);
    input["id"] = json!(id(17));
    let created = step(&input).unwrap();
    assert_eq!(
        created["remove"],
        json!([id(MAX_GRANTS)]),
        "insertion order breaks age ties"
    );
    assert_eq!(created["grant"], grant(17, SERVER, ORIGIN, 5));
    input["ticket"] = ticket(&id(2), ORIGIN);
    assert_eq!(step(&input).unwrap()["remove"], json!([id(2)]));
    input["ticket"] = ticket(&id(2), "https://different.example");
    assert_eq!(step(&input).unwrap()["remove"], json!([id(MAX_GRANTS)]));
}

#[test]
fn explicit_revocation_requires_a_live_exact_id() {
    let mut input = request("revoke", vec![grant(10, SERVER, ORIGIN, 0)], 60_000);
    input["id"] = json!(id(10).to_uppercase());
    assert_eq!(step(&input).unwrap(), Value::Null);
    input["id"] = json!(id(10));
    assert_eq!(step(&input).unwrap(), json!(id(10)));
    input["now"] = json!(TTL_MS);
    assert_eq!(step(&input).unwrap(), Value::Null);
}

#[test]
fn malformed_snapshots_and_overflow_do_not_produce_a_grant() {
    let mut input = request("use", vec![grant(1, SERVER, ORIGIN, 0)], 8);
    input["ticket"] = ticket(SERVER, ORIGIN);
    input["grants"][0]["uses"] = json!(JS_MAX_INTEGER);
    assert_eq!(step(&input).unwrap(), Value::Null);
    input["grants"][0]["expiresAt"] = json!(TTL_MS + 5);
    assert!(step(&input).is_err());
    input["grants"] = json!([grant(1, SERVER, ORIGIN, 0), grant(1, SERVER, ORIGIN, 0)]);
    assert!(step(&input).is_err());
    input["grants"] = json!(
        (1..=17)
            .map(|i| grant(i, SERVER, ORIGIN, 0))
            .collect::<Vec<_>>()
    );
    assert!(step(&input).is_err());

    let mut creation = request("create", vec![], JS_MAX_INTEGER);
    creation["id"] = json!(id(1));
    creation["ticket"] = ticket(SERVER, ORIGIN);
    assert!(step(&creation).is_err());
}

fn ledger_request(handle: &str, event: &str, now: i64) -> Value {
    json!({"handle":handle,"event":event,"epoch":EPOCH,"generation":4,"now":now})
}

fn new_ledger(handle: &str) {
    ledger(&json!({"handle":handle,"event":"open"})).unwrap();
}

fn create_grant(handle: &str, ordinal: usize, server: &str, now: i64) -> Value {
    let mut grant = ledger_request(handle, "create", now);
    grant["id"] = json!(id(ordinal));
    grant["ticket"] = ticket(server, ORIGIN);
    ledger(&grant).unwrap()
}

#[test]
fn approval_grant_ledger_keeps_brokers_isolated_and_releases_closed_brokers() {
    let (first, second) = (id(100), id(101));
    new_ledger(&first);
    new_ledger(&second);
    create_grant(&first, 1, SERVER, 0);
    assert_eq!(ledger(&ledger_request(&second, "list", 0)).unwrap(), json!([]));
    assert_eq!(ledger(&ledger_request(&first, "list", 0)).unwrap()[0]["id"], id(1));
    let close = json!({"handle":first,"event":"close"});
    ledger(&close).unwrap();
    assert!(ledger(&ledger_request(&first, "list", 0)).is_err());
    new_ledger(&first);
    assert_eq!(ledger(&ledger_request(&first, "list", 0)).unwrap(), json!([]));
    ledger(&close).unwrap();
    ledger(&json!({"handle":second,"event":"close"})).unwrap();
}

#[test]
fn approval_grant_ledger_requires_an_unspent_use_plan_for_the_exact_scope() {
    let broker = id(100);
    new_ledger(&broker);
    create_grant(&broker, 1, SERVER, 0);
    let mut use_request = ledger_request(&broker, "use", 50);
    use_request["ticket"] = ticket(SERVER, ORIGIN);
    let plan = ledger(&use_request).unwrap();
    assert_eq!(ledger(&ledger_request(&broker, "list", 0)).unwrap()[0]["uses"], 1);
    use_request["event"] = json!("apply");
    use_request["plan"] = plan;
    let mut other_server = use_request.clone();
    other_server["ticket"] = ticket(&id(9), ORIGIN);
    let mut other_site = use_request.clone();
    other_site["ticket"] = ticket(SERVER, "https://other.example");
    for wrong in [other_server, other_site] {
        assert_eq!(ledger(&wrong).unwrap(), Value::Null);
    }
    assert_eq!(ledger(&use_request).unwrap()["uses"], 2);
    assert_eq!(ledger(&use_request).unwrap(), Value::Null);
    ledger(&json!({"handle":broker,"event":"close"})).unwrap();
}

#[test]
fn approval_grant_ledger_rechecks_epoch_generation_and_expiry_when_applying() {
    let broker = id(100);
    new_ledger(&broker);
    create_grant(&broker, 1, SERVER, 0);
    let mut apply_request = ledger_request(&broker, "use", 50);
    apply_request["ticket"] = ticket(SERVER, ORIGIN);
    apply_request["plan"] = ledger(&apply_request).unwrap();
    apply_request["event"] = json!("apply");
    for (field, value) in [("now", json!(TTL_MS)), ("generation", json!(5)), ("epoch", json!(id(5)))] {
        let mut stale = apply_request.clone();
        stale[field] = value;
        assert_eq!(ledger(&stale).unwrap(), Value::Null);
    }
    assert_eq!(ledger(&ledger_request(&broker, "list", 0)).unwrap()[0]["uses"], 1);
    ledger(&json!({"handle":broker,"event":"close"})).unwrap();
}

#[test]
fn approval_grant_ledger_replaces_and_evicts_in_creation_order() {
    let broker = id(100);
    new_ledger(&broker);
    for i in 1..=MAX_GRANTS {
        create_grant(&broker, i, &id(i), 5);
    }
    assert_eq!(create_grant(&broker, 20, &id(2), 5)["remove"][0]["id"], id(2));
    assert_eq!(create_grant(&broker, 21, SERVER, 5)["remove"][0]["id"], id(1));
    let view = ledger(&ledger_request(&broker, "list", 6)).unwrap();
    assert_eq!(view.as_array().unwrap().len(), MAX_GRANTS);
    assert_eq!(view[0]["id"], id(3));
    ledger(&json!({"handle":broker,"event":"close"})).unwrap();
}

#[test]
fn approval_grant_ledger_revocation_and_pruning_remove_the_authoritative_records() {
    let broker = id(100);
    new_ledger(&broker);
    create_grant(&broker, 1, SERVER, 0);
    create_grant(&broker, 2, &id(9), 10);
    let mut revoke = ledger_request(&broker, "revoke", 5);
    revoke["id"] = json!(id(1));
    assert_eq!(ledger(&revoke).unwrap()["id"], id(1));
    assert_eq!(ledger(&revoke).unwrap(), Value::Null);
    let mut prune = ledger_request(&broker, "prune", 20);
    prune["current"] = json!(true);
    prune["allowedOrigins"] = json!([]);
    assert_eq!(ledger(&prune).unwrap()[0]["id"], id(2));
    assert_eq!(ledger(&ledger_request(&broker, "clear", 30)).unwrap(), 0);
    assert_eq!(ledger(&ledger_request(&broker, "list", 30)).unwrap(), json!([]));
    ledger(&json!({"handle":broker,"event":"close"})).unwrap();
}
