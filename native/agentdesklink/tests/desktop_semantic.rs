//! Desktop semantic-tier contract tests, driven through the real MCP stdio
//! server against the scripted fake helper in `tests/support`. They run on
//! Windows and Linux and never touch the real desktop.
//!
//! Each test names the Node.js test it replaces.

mod support;

use serde_json::{Value, json};
use std::{thread, time::Duration};
use support::{Broker, Client, Fake, element, error_code};

fn standard(dir: &std::path::Path, script: Value) -> (Fake, Client) {
    let fake = Fake::new(dir).script(script);
    let config = fake.config(json!({"operationMode":"standard"}));
    let client = Client::launch(Some(&config), dir, Some(&fake));
    (fake, client)
}

fn read_only(dir: &std::path::Path, script: Value) -> (Fake, Client) {
    let fake = Fake::new(dir).script(script);
    let config = fake.config(json!({"operationMode":"read_only"}));
    let client = Client::launch(Some(&config), dir, Some(&fake));
    (fake, client)
}

fn ask(dir: &std::path::Path, fake: &Fake, broker: &Broker) -> Client {
    let config = fake.config(json!({"operationMode":"ask"}));
    let env = broker.env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Client::launch_with(Some(&config), dir, Some(fake), &env)
}

fn two_windows() -> Value {
    let window = |x: f64| {
        json!({"bounds":{"x":x,"y":-5.0,"width":300.0,"height":200.0,
            "coordinate_space":if cfg!(target_os = "macos") {"desktop_points_top_left"} else {"desktop_physical_pixels"}},
            "display_ids":["display-1"],"minimized":false})
    };
    json!([
        {"target_id":"t_one","application_id":"fixture","label":"Same title","window":window(-1200.0)},
        {"target_id":"t_two","application_id":"fixture","label":"Same title","window":window(40.0)},
    ])
}

// Replaces desktop.test.ts: "two same-title windows enumerate with distinct
// opaque ids and negative geometry preserved", "forged and cross-app targets
// are rejected before any native open", "open selects exactly the supplied id
// and both sessions snapshot independently", "ids stay stable across
// discovery and a retired id becomes unavailable".
#[test]
fn discovery_open_and_session_identity_follow_the_issued_targets() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = read_only(dir.path(), json!({"targets": two_windows()}));
    let listed = client.call("adl_targets", json!({"surface":"desktop"}));
    let rows = listed["targets"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{listed}");
    assert_ne!(rows[0]["target_id"], rows[1]["target_id"]);
    assert_eq!(rows[0]["name"], rows[1]["name"]);
    assert_eq!(rows[0]["window"]["bounds"]["x"], -1200.0);
    assert_eq!(rows[0]["window"]["bounds"]["y"], -5.0);
    assert!(rows.iter().all(|row| row["application"] == "fixture"));

    // A target id the helper never issued never reaches the helper.
    let forged = client.open_desktop("t_forged", "background_semantic");
    assert_eq!(error_code(&forged), "E_TARGET_NOT_FOUND");
    assert_eq!(fake.count("open"), 0);

    // Two sessions on different targets snapshot independently.
    let first = client.open_desktop("t_one", "background_semantic");
    let second = client.open_desktop("t_two", "background_semantic");
    let (a, b) = (
        first["session_id"].as_str().unwrap(),
        second["session_id"].as_str().unwrap(),
    );
    assert_ne!(a, b);
    let opens = fake.ops("open");
    assert_eq!(opens.len(), 2);
    assert_eq!(opens[0]["target_id"], "t_one");
    assert_eq!(opens[1]["target_id"], "t_two");
    assert_eq!(opens[0]["mode"], "background_semantic");
    client.observe(a);
    client.observe(b);
    let snapshots = fake.ops("snapshot");
    assert_eq!(snapshots[0]["target_id"], "t_one");
    assert_eq!(snapshots[1]["target_id"], "t_two");
    assert_ne!(snapshots[0]["session_id"], snapshots[1]["session_id"]);

    // Closing one session leaves its sibling usable (closing one native session
    // preserves its sibling session).
    assert_eq!(
        client.call("adl_close", json!({"session_id":a}))["closed"],
        true
    );
    assert_eq!(client.observe(b)["ok"], true);
    assert_eq!(error_code(&client.observe(a)), "E_TARGET_NOT_FOUND");

    // Ids stay stable across discovery; a window that disappears is retired.
    let again = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(again["targets"], listed["targets"]);
    let mut fake = fake;
    fake.update(json!({"targets": [two_windows()[1].clone()]}));
    let after = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(after["targets"].as_array().unwrap().len(), 1);
    let opens_before = fake.count("open");
    let retired = client.open_desktop("t_one", "background_semantic");
    assert_eq!(error_code(&retired), "E_TARGET_NOT_FOUND");
    assert_eq!(fake.count("open"), opens_before);
    assert_eq!(fake.launches().len(), 1);
}

// Replaces desktop.test.ts: "duplicate target ids in discovery fail closed and
// kill the client without respawn", "cross-app and malformed discovery
// payloads kill the client".
#[test]
fn invalid_discovery_stops_the_helper_and_never_respawns_it() {
    let other_app = json!([{"target_id":"t_other","application_id":"someone-else","label":"x",
        "window":{"bounds":{"x":0.0,"y":0.0,"width":1.0,"height":1.0,
            "coordinate_space":if cfg!(target_os = "macos") {"desktop_points_top_left"} else {"desktop_physical_pixels"}},
            "display_ids":[],"minimized":false}}]);
    let duplicates = {
        let mut rows = two_windows();
        rows[1]["target_id"] = json!("t_one");
        rows
    };
    let cases = [
        ("duplicate ids", json!({"targets":duplicates})),
        ("another application's target", json!({"targets":other_app})),
        (
            "unknown protocol",
            json!({"discover":{"protocol_version":3}}),
        ),
        (
            "malformed target id",
            json!({"target":{"target_id":"not-a-target"}}),
        ),
        (
            "non-finite geometry",
            json!({"target":{"window":{"bounds":{"width":-1.0}}}}),
        ),
        (
            "wrong coordinate space",
            json!({"target":{"window":{"bounds":{"coordinate_space":"screen"}}}}),
        ),
    ];
    for (name, script) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (fake, mut client) = read_only(dir.path(), script);
        let first = client.call("adl_targets", json!({"surface":"desktop"}));
        assert_eq!(
            error_code(&first),
            "E_BACKEND_UNAVAILABLE",
            "{name}: {first}"
        );
        // Later calls never respawn the helper.
        let second = client.call("adl_targets", json!({"surface":"desktop"}));
        assert_eq!(
            error_code(&second),
            "E_BACKEND_UNAVAILABLE",
            "{name}: {second}"
        );
        assert_eq!(fake.launches().len(), 1, "{name}");
        assert_eq!(fake.count("discover"), 1, "{name}");
    }
}

// Replaces desktop.test.ts: "helper death invalidates every session and never
// respawns".
#[test]
fn helper_death_invalidates_every_session_without_respawn() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = read_only(
        dir.path(),
        json!({"targets": two_windows(), "ops": {"snapshot": [{}, {"exit": true}]}}),
    );
    client.call("adl_targets", json!({"surface":"desktop"}));
    let first = client.open_desktop("t_one", "background_semantic");
    let second = client.open_desktop("t_two", "background_semantic");
    let (a, b) = (
        first["session_id"].as_str().unwrap().to_owned(),
        second["session_id"].as_str().unwrap().to_owned(),
    );
    assert_eq!(client.observe(&a)["ok"], true);
    let died = client.observe(&a);
    assert_eq!(error_code(&died), "E_BACKEND_UNAVAILABLE", "{died}");
    for session in [&a, &b] {
        assert_eq!(error_code(&client.observe(session)), "E_TARGET_NOT_FOUND");
    }
    let rediscovered = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(error_code(&rediscovered), "E_BACKEND_UNAVAILABLE");
    assert_eq!(fake.launches().len(), 1, "the helper must not be respawned");
}

// Replaces desktop.test.ts: "windows helper without verified
// autofocusing_disabled exposes no mutation capabilities" (and the Linux
// probe_guarded_semantic equivalent from linux-desktop.test.ts).
#[test]
fn a_helper_without_its_focus_guarantee_exposes_no_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let key = if cfg!(windows) {
        "autofocusing_disabled"
    } else {
        "focus_control"
    };
    let (fake, mut client) = standard(dir.path(), json!({"discover":{(key):null}}));
    let listed = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(listed["targets"][0]["read_only"], true, "{listed}");
    let target = listed["targets"][0]["target_id"].as_str().unwrap();
    let opened = client.open_desktop(target, "background_semantic");
    assert_eq!(opened["read_only"], true);
    let capabilities: Vec<_> = opened["capabilities"].as_array().unwrap().iter().collect();
    assert!(
        !capabilities.contains(&&json!("prepare_desktop")),
        "{opened}"
    );
    let session = opened["session_id"].as_str().unwrap();
    let observed = client.observe(session);
    let reply = client.call(
        "adl_act",
        json!({"action":"click","session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok"}),
    );
    assert_eq!(error_code(&reply), "E_POLICY_DENIED", "{reply}");
    assert_eq!(fake.count("act"), 0);
}

// Replaces application-lifecycle: helper arguments for every tier and
// native-tier.test.ts: "every helper receives --operation-mode standard|ask
// only for a tier without --allow-all or a controls file"; linux-desktop.test.ts:
// "helper args are the Linux flags only".
#[test]
fn helper_arguments_carry_only_the_tier_flag_unless_a_controls_file_decides() {
    let cases: [(&str, Option<&str>, &[&str]); 4] = [
        ("read_only", None, &[]),
        ("standard", None, &["--operation-mode", "standard"]),
        ("ask", None, &["--operation-mode", "ask"]),
        ("standard", Some("controls"), &["--controls-file"]),
    ];
    for (mode, controls, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::new(dir.path());
        let mut desktop = json!({"operationMode":mode});
        if controls.is_some() {
            desktop["controlsPath"] = json!(fake.controls());
        }
        let config = fake.config(desktop);
        let broker = Broker::start();
        let env = broker.env();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut client = Client::launch_with(Some(&config), dir.path(), Some(&fake), &env);
        client.call("adl_targets", json!({"surface":"desktop"}));
        let launches = fake.launches();
        assert_eq!(launches.len(), 1);
        let args: Vec<_> = launches[0]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(args[0], "--app-id");
        assert_eq!(args[1], "fixture");
        assert_eq!(args[2], "--app-path");
        assert_eq!(&args[4..4 + expected.len()], expected, "{mode}: {args:?}");
        assert_eq!(
            args.len(),
            4 + expected.len() + usize::from(controls.is_some()),
            "{args:?}"
        );
        for forbidden in [
            "--allow-all",
            "--all-apps",
            "--restrict-targets",
            "--lifecycle-enabled",
            "--visual-enabled",
        ] {
            assert!(
                !args.iter().any(|arg| arg == forbidden),
                "{forbidden} in {args:?}"
            );
        }
        // Engine credentials never reach the helper's environment.
        assert_eq!(launches[0]["adl_env"], json!([]), "{mode}");
    }
}

// Replaces native-tier.test.ts: "standard tier on Windows and macOS: ordinary
// actions run, consequential and sensitive controls are refused with specific
// reasons, read_only is observe-only" and the all-operation test "permits
// semantic input without a controls file".
#[test]
fn standard_tier_runs_ordinary_actions_and_refuses_the_rest_before_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = standard(
        dir.path(),
        json!({"elements":[
            {"id":"e_ok","role":"button","name":"OK","enabled":true},
            {"id":"e_off","role":"button","name":"Disabled","enabled":false},
            {"id":"e_pwd","role":"textbox","name":"Password","enabled":true,"sensitive":true,"value":"hunter2-secret"}],
        "ops":{"act":[{},{"error":{"code":"E_APPROVAL_REQUIRED"}}]}}),
    );
    let session = client.open_session();
    let observed = client.observe(&session);
    // Sensitive content never leaves the adapter.
    assert_eq!(element(&observed, "[redacted]")["id"], "e_pwd");
    assert!(!observed.to_string().contains("hunter2"));
    let revision = observed["revision"].clone();
    let click = |id: &str, revision: &Value| json!({"action":"click","session_id":session,"expected_revision":revision,"element_id":id});
    // Sensitive and disabled controls are refused without a helper request.
    for id in ["e_pwd", "e_off"] {
        let refused = client.call("adl_act", click(id, &revision));
        assert_eq!(error_code(&refused), "E_POLICY_DENIED", "{id}: {refused}");
    }
    assert_eq!(fake.count("act"), 0);
    // An unpublished element id is a stale reference, not a dispatch.
    let unknown = client.call("adl_act", click("e_missing", &revision));
    assert_eq!(error_code(&unknown), "E_STALE_STATE");
    assert_eq!(fake.count("act"), 0);
    // The ordinary action runs once, with the native revision and no approval flag.
    let done = client.call("adl_act", click("e_ok", &revision));
    assert_eq!(done["status"], "applied", "{done}");
    let acts = fake.ops("act");
    assert_eq!(acts.len(), 1);
    assert_eq!(acts[0]["element_id"], "e_ok");
    assert_eq!(acts[0]["action"], "click");
    assert_eq!(acts[0]["expected_revision"], 1);
    assert!(acts[0].get("approved").is_none());
    // The helper's own refusal of a consequential control leaves the session usable.
    let observed = client.observe(&session);
    let refused = client.call("adl_act", click("e_ok", &observed["revision"]));
    assert_eq!(error_code(&refused), "E_APPROVAL_REQUIRED", "{refused}");
    assert_eq!(client.observe(&session)["ok"], true);
}

// Replaces native-tier.test.ts: "standard tier ... read_only is observe-only".
#[test]
fn read_only_tier_is_observe_only_and_offers_no_write_tools() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = read_only(dir.path(), json!({}));
    let session = client.open_session();
    let observed = client.observe(&session);
    assert_eq!(observed["read_only"], true);
    let reply = client.call(
        "adl_act",
        json!({"action":"click","session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok"}),
    );
    assert_eq!(error_code(&reply), "E_POLICY_DENIED", "{reply}");
    // The write tool is not even listed, so calling it is a protocol error.
    let wire = client.wire("adl_prepare_desktop", json!({"session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok","action":{"operation":"click"}}));
    assert_eq!(wire["error"]["code"], -32602, "{wire}");
    let tools = client.send("tools/list", json!({}));
    let tools = client.wait(tools);
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(!names.contains(&"adl_prepare_desktop") && !names.contains(&"adl_approvals"));
    assert_eq!(fake.count("act"), 0);
}

// Replaces native-tier.test.ts: "ask tier: a consequential native action waits
// for one host approval, executes exactly once with approved:true, and the next
// one asks again" and "ask tier: helper-only terms such as Confirm and
// キャンセル reach the host approval and dispatch once with approved:true".
#[test]
fn ask_tier_dispatches_exactly_once_and_only_after_the_host_approves() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::start();
    let fake = Fake::new(dir.path()).script(json!({"elements":[
        {"id":"e_confirm","role":"button","name":"Confirm","enabled":true},
        {"id":"e_cancel","role":"button","name":"キャンセル","enabled":true}]}));
    let mut client = ask(dir.path(), &fake, &broker);
    assert_eq!(
        client.call("adl_capabilities", json!({}))["operation_mode"],
        "ask"
    );
    let session = client.open_session();
    for (round, id) in ["e_confirm", "e_cancel"].into_iter().enumerate() {
        let observed = client.observe(&session);
        let prepared = client.call("adl_prepare_desktop", json!({"session_id":session,
            "expected_revision":observed["revision"],"element_id":id,"action":{"operation":"click"}}));
        assert_eq!(prepared["status"], "pending", "{prepared}");
        let ticket = prepared["confirmation_id"].clone();
        // Nothing reaches the helper while the host has not decided.
        assert_eq!(fake.count("act"), round);
        let summaries = broker.summaries();
        assert_eq!(summaries.len(), round + 1);
        let summary = &summaries[round];
        assert_eq!(summary["action"], "click");
        assert_eq!(summary["surface"], "desktop");
        assert_eq!(summary["application"], "fixture");
        assert_eq!(summary["risk"], "consequential");
        let commit = json!({"action":"commit","session_id":session,
            "confirmation_id":ticket,"expected_revision":prepared["revision"]});
        let early = client.call("adl_act", commit.clone());
        assert_eq!(early["status"], "pending", "{early}");
        assert_eq!(fake.count("act"), round);

        broker.decide("approved");
        let sent = client.call("adl_act", commit.clone());
        assert_eq!(sent["status"], "applied", "{sent}");
        assert_eq!(fake.count("act"), round + 1);
        let act = fake.ops("act").pop().unwrap();
        assert_eq!(act["element_id"], id);
        assert_eq!(act["approved"], true);
        assert_eq!(broker.consumed(), round + 1);
        // The confirmation is single-use.
        let replay = client.call("adl_act", commit);
        assert_eq!(error_code(&replay), "E_STALE_STATE", "{replay}");
        assert_eq!(fake.count("act"), round + 1);
    }
}

// Replaces native-tier.test.ts: "ask tier: denial, a changed native revision, a
// secret value and a sensitive control never dispatch".
#[test]
fn ask_tier_denial_revision_change_secret_and_sensitive_control_never_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::start();
    let fake = Fake::new(dir.path()).script(json!({"elements":[
        {"id":"e_ok","role":"button","name":"OK","enabled":true},
        {"id":"e_go","role":"button","name":"Go","enabled":true},
        {"id":"e_token","role":"textbox","name":"API token","enabled":true,"value":""},
        {"id":"e_pwd","role":"textbox","name":"Password","enabled":true,"sensitive":true}]}));
    let mut fake = fake;
    let mut client = ask(dir.path(), &fake, &broker);
    let session = client.open_session();
    let prepare = |client: &mut Client, id: &str, action: Value| {
        let observed = client.observe(&session);
        client.call(
            "adl_prepare_desktop",
            json!({"session_id":session,
            "expected_revision":observed["revision"],"element_id":id,"action":action}),
        )
    };
    let commit = |client: &mut Client, prepared: &Value| {
        client.call("adl_act", json!({"action":"commit","session_id":session,
            "confirmation_id":prepared["confirmation_id"],"expected_revision":prepared["revision"]}))
    };

    // Denied by the host.
    let prepared = prepare(&mut client, "e_ok", json!({"operation":"click"}));
    broker.decide("denied");
    let denied = commit(&mut client, &prepared);
    assert_eq!(error_code(&denied), "E_APPROVAL_DENIED", "{denied}");
    assert_eq!(fake.count("act"), 0);
    assert_eq!(broker.consumed(), 0);

    // The denial stands for the exact operation: it is not asked again.
    let requests = broker.summaries().len();
    let again = prepare(&mut client, "e_ok", json!({"operation":"click"}));
    assert_eq!(error_code(&again), "E_APPROVAL_DENIED", "{again}");
    assert_eq!(again["error"]["request_id"], prepared["confirmation_id"], "{again}");
    assert_eq!(broker.summaries().len(), requests);

    // The native revision changed after the request was prepared.
    let prepared = prepare(&mut client, "e_go", json!({"operation":"click"}));
    broker.decide("approved");
    fake.update(json!({"force_revision": 41}));
    let stale = commit(&mut client, &prepared);
    assert_eq!(error_code(&stale), "E_STALE_STATE", "{stale}");
    assert_eq!(fake.count("act"), 0);
    assert_eq!(broker.consumed(), 0);
    fake.update(json!({"force_revision": null}));

    // A secret value is withheld from the approval request and from the helper
    // until the host approves.
    let secret = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
    let prepared = prepare(
        &mut client,
        "e_token",
        json!({"operation":"fill","value":secret}),
    );
    assert_eq!(prepared["status"], "pending", "{prepared}");
    let summary = broker.summaries().pop().unwrap();
    assert_eq!(summary["value"]["kind"], "secret", "{summary}");
    assert_eq!(summary["value"]["length"], secret.len());
    assert!(!summary.to_string().contains(secret));
    assert!(!prepared.to_string().contains(secret));
    assert_eq!(fake.count("act"), 0);

    // A sensitive control cannot even be proposed for approval (a second
    // session, because the first one still holds a pending request).
    let requests = broker.summaries().len();
    let other = client.open_session();
    let observed = client.observe(&other);
    let sensitive = client.call(
        "adl_prepare_desktop",
        json!({"session_id":other,
        "expected_revision":observed["revision"],"element_id":"e_pwd",
        "action":{"operation":"fill","value":"x"}}),
    );
    assert_eq!(error_code(&sensitive), "E_POLICY_DENIED", "{sensitive}");
    assert_eq!(broker.summaries().len(), requests);
    assert_eq!(fake.count("act"), 0);
}

// Replaces native-tier.test.ts: "ask tier: emergency stop and a missing broker
// fail closed, and a helper outside ask mode rejects the field".
#[test]
fn ask_tier_without_a_broker_offers_no_write_path_and_plain_acts_carry_no_approval() {
    let dir = tempfile::tempdir().unwrap();
    // No broker: the ask tier degrades to read only and publishes no write tool.
    let fake = Fake::new(dir.path());
    let config = fake.config(json!({"operationMode":"ask"}));
    let mut client = Client::launch(Some(&config), dir.path(), Some(&fake));
    assert_eq!(
        client.call("adl_capabilities", json!({}))["operation_mode"],
        "read_only"
    );
    let session = client.open_session();
    let observed = client.observe(&session);
    assert_eq!(observed["read_only"], true);
    let prepared = client.wire("adl_prepare_desktop", json!({"session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok","action":{"operation":"click"}}));
    assert_eq!(prepared["error"]["code"], -32602, "{prepared}");
    assert!(!fake.requests().iter().any(|request| request["op"] == "act"));
    drop(client);

    // With a broker, a plain act reaches the helper without any approved field:
    // only a committed ticket may carry it.
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::start();
    let fake = Fake::new(dir.path())
        .script(json!({"ops":{"act":[{"error":{"code":"E_APPROVAL_REQUIRED"}}]}}));
    let mut client = ask(dir.path(), &fake, &broker);
    let session = client.open_session();
    let observed = client.observe(&session);
    let refused = client.call(
        "adl_act",
        json!({"action":"click","session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok"}),
    );
    assert_eq!(error_code(&refused), "E_APPROVAL_REQUIRED", "{refused}");
    let acts = fake.ops("act");
    assert_eq!(acts.len(), 1);
    assert!(acts[0].get("approved").is_none(), "{:?}", acts[0]);
    assert!(broker.summaries().is_empty());
}

// Replaces native-tier.test.ts: "native Close and 保存しない never dispatch
// before approval on any adapter".
#[test]
fn close_and_do_not_save_controls_wait_for_approval_before_any_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::start();
    let fake = Fake::new(dir.path()).script(json!({"elements":[
        {"id":"e_close","role":"button","name":"Close","enabled":true},
        {"id":"e_nosave","role":"button","name":"保存しない","enabled":true}]}));
    let mut client = ask(dir.path(), &fake, &broker);
    let session = client.open_session();
    for id in ["e_close", "e_nosave"] {
        let observed = client.observe(&session);
        let prepared = client.call("adl_prepare_desktop", json!({"session_id":session,
            "expected_revision":observed["revision"],"element_id":id,"action":{"operation":"click"}}));
        assert_eq!(prepared["status"], "pending", "{prepared}");
        broker.decide("denied");
        let denied = client.call("adl_act", json!({"action":"commit","session_id":session,
            "confirmation_id":prepared["confirmation_id"],"expected_revision":prepared["revision"]}));
        assert_eq!(error_code(&denied), "E_APPROVAL_DENIED", "{denied}");
    }
    assert_eq!(fake.count("act"), 0);
}

// Replaces desktop.test.ts: "native top-level may_have_executed propagates
// through safeError" and "native may_have_executed false never surfaces as
// executed"; native-cancel-contract.test.ts for the semantic act path.
#[test]
fn may_have_executed_is_reported_as_uncertain_and_false_is_never_reported_as_executed() {
    // (script step, expected code, whether the session survives)
    let cases = [
        (
            json!({"error":{"code":"E_STALE_REVISION"}}),
            "E_STALE_STATE",
            true,
        ),
        (
            json!({"error":{"code":"E_INTERNAL","may_have_executed":false}}),
            "E_INTERNAL",
            true,
        ),
        (
            json!({"error":{"code":"E_INTERNAL","may_have_executed":true}}),
            "E_WRITE_UNCERTAIN",
            false,
        ),
        (
            json!({"error":{"code":"E_INTERNAL"},"top_may_have_executed":true}),
            "E_WRITE_UNCERTAIN",
            false,
        ),
        (
            json!({"error":{"code":"E_PARTIAL_EXECUTION"}}),
            "E_WRITE_UNCERTAIN",
            false,
        ),
        (
            json!({"result":{"applied":false}}),
            "E_WRITE_UNCERTAIN",
            false,
        ),
        (
            json!({"result":{"applied":true,"action":"fill"}}),
            "E_WRITE_UNCERTAIN",
            false,
        ),
        (json!({"raw":"not json"}), "E_WRITE_UNCERTAIN", false),
        (
            json!({"request_id":"some-other-request"}),
            "E_WRITE_UNCERTAIN",
            false,
        ),
    ];
    for (step, code, survives) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (fake, mut client) = standard(dir.path(), json!({"ops":{"act":[step.clone()]}}));
        let session = client.open_session();
        let observed = client.observe(&session);
        let reply = client.call(
            "adl_act",
            json!({"action":"click","session_id":session,
            "expected_revision":observed["revision"],"element_id":"e_ok"}),
        );
        assert_eq!(error_code(&reply), code, "{step}: {reply}");
        assert_eq!(fake.count("act"), 1, "{step}");
        let after = client.observe(&session);
        if survives {
            assert_eq!(after["ok"], true, "{step}: {after}");
        } else {
            // An uncertain write closes the session; the helper is not retried.
            assert!(after["ok"] != true, "{step}: {after}");
            assert_eq!(fake.count("act"), 1, "{step}");
            assert_eq!(fake.launches().len(), 1, "{step}");
        }
    }
}

// Replaces desktop.test.ts: "aborting a pending snapshot kills the helper and
// no late action lands" and native-cancel-contract.test.ts: "aborting a queued
// call does not cancel somebody else's pending physical request".
#[test]
fn cancelling_a_pending_snapshot_stops_the_helper_so_no_late_action_lands() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = standard(
        dir.path(),
        json!({"ops":{"snapshot":[{}, {"delay_ms":30000}], "act":[{}]}}),
    );
    let session = client.open_session();
    assert_eq!(client.observe(&session)["ok"], true);
    let pending = client.send_call("adl_observe", json!({"session_id":session}));
    fake.wait_request("snapshot", 2);
    // MCP drops the reply of a cancelled request, so the effect is what we observe.
    client.cancel(pending);
    // The helper is gone: nothing can be dispatched afterwards and it is not respawned.
    let reply = client.call(
        "adl_act",
        json!({"action":"click","session_id":session,
        "expected_revision":1,"element_id":"e_ok"}),
    );
    assert!(reply["ok"] != true, "{reply}");
    assert_eq!(fake.count("act"), 0);
    assert_eq!(fake.launches().len(), 1);
}

// Replaces application-lifecycle-contract.test.ts: "in-flight lifecycle
// cancels without acquiring physical input" for the semantic act path:
// a cancelled write reports uncertainty and sends no physical cancel.
#[test]
fn cancelling_an_in_flight_act_reports_uncertainty_and_never_sends_cancel_input() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = standard(dir.path(), json!({"ops":{"act":[{"delay_ms":30000}]}}));
    let session = client.open_session();
    let observed = client.observe(&session);
    let call = client.send_call(
        "adl_act",
        json!({"action":"click","session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok"}),
    );
    fake.wait_request("act", 1);
    // MCP drops the reply of a cancelled request, so the effect is what we observe:
    // the write may have run, so the session is closed and the helper is stopped.
    client.cancel(call);
    let after = client.observe(&session);
    assert_eq!(error_code(&after), "E_TARGET_NOT_FOUND", "{after}");
    let targets = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(error_code(&targets), "E_BACKEND_UNAVAILABLE", "{targets}");
    thread::sleep(Duration::from_millis(100));
    assert!(!fake.events().iter().any(|event| {
        event["event"]
            .as_str()
            .is_some_and(|name| name.starts_with("cancel_input"))
    }));
    assert_eq!(fake.count("act"), 1);
    assert_eq!(fake.launches().len(), 1);
}

// Replaces visual-engine.test.ts: "shutdown cancels in-flight capture and
// rejects subsequent observations" (here for a semantic write; the capture
// variant of the same shutdown path is the Windows-only visual suite).
#[test]
fn shutting_down_cancels_an_in_flight_helper_call_without_waiting_for_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = standard(dir.path(), json!({"ops":{"act":[{"delay_ms":30000}]}}));
    let session = client.open_session();
    let observed = client.observe(&session);
    let _call = client.send_call(
        "adl_act",
        json!({"action":"click","session_id":session,
        "expected_revision":observed["revision"],"element_id":"e_ok"}),
    );
    fake.wait_request("act", 1);
    let started = std::time::Instant::now();
    assert_eq!(
        client.finish(),
        Some(true),
        "the server must exit cleanly when its client goes away"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

// Replaces desktop.test.ts: "aborting a pending snapshot ..." (the late reply
// half): a read that timed out is drained before the next request is written.
#[test]
fn a_timed_out_wait_leaves_its_late_reply_to_be_drained_before_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = read_only(
        dir.path(),
        json!({"ops":{"snapshot":[{}, {"delay_ms":700}]}}),
    );
    let session = client.open_session();
    client.observe(&session);
    let waited = client.call(
        "adl_wait",
        json!({"session_id":session,
        "condition":{"name":"Never appears"},"timeout_ms":150}),
    );
    assert_eq!(error_code(&waited), "E_TIMEOUT", "{waited}");
    // The next call must wait for the late reply instead of racing it.
    assert_eq!(client.observe(&session)["ok"], true);
    let events = fake.events();
    let at = |kind: &str| -> Vec<u64> {
        events
            .iter()
            .filter(|event| {
                event["event"] == kind
                    && (event["op"] == "snapshot" || event["request"]["op"] == "snapshot")
            })
            .map(|event| event["at_ms"].as_u64().unwrap())
            .collect()
    };
    let (arrived, replied) = (at("arrived"), at("reply"));
    assert_eq!(arrived.len(), 3, "{events:?}");
    assert_eq!(replied.len(), 3);
    for next in 1..arrived.len() {
        assert!(
            arrived[next] >= replied[next - 1],
            "request {next} arrived at {} before the previous reply at {}",
            arrived[next],
            replied[next - 1]
        );
    }
    assert!(
        replied[1] - arrived[1] >= 600,
        "the second reply was meant to be late"
    );
    assert_eq!(fake.launches().len(), 1);
}

// Replaces desktop.test.ts: "engine serializes discovery and actions and drops
// desktop sessions on helper invalidation" and application-lifecycle-contract
// .test.ts: "concurrent lifecycle calls are dispatched in FIFO order".
#[test]
fn concurrent_desktop_calls_reach_the_helper_in_arrival_order() {
    // Discoveries and opens are the shortest paths to the helper, so the order in
    // which the calls were sent is the order in which they join the line.
    let dir = tempfile::tempdir().unwrap();
    let targets: Vec<_> = (0..3)
        .map(|index| {
            let mut target = two_windows()[0].clone();
            target["target_id"] = json!(format!("t_{index}"));
            target
        })
        .collect();
    let (fake, mut client) = read_only(
        dir.path(),
        json!({"targets": targets, "ops":{"discover":[{}, {"delay_ms":4000}]}}),
    );
    client.call("adl_targets", json!({"surface":"desktop"}));
    let holder = client.send_call("adl_targets", json!({"surface":"desktop"}));
    fake.wait_request("discover", 2);
    // Seven callers queue behind it, one every 250 ms (slack for a loaded machine).
    let queued: [Option<usize>; 7] = [Some(0), None, Some(1), None, Some(2), None, None];
    let mut calls = vec![holder];
    let mut expected = Vec::new();
    for entry in queued {
        match entry {
            Some(index) => {
                let target = format!("t_{index}");
                calls.push(client.send_call(
                    "adl_open",
                    json!({"target_id":target,"mode":"background_semantic"}),
                ));
                expected.push(("open".to_owned(), target));
            }
            None => {
                calls.push(client.send_call("adl_targets", json!({"surface":"desktop"})));
                expected.push(("discover".to_owned(), String::new()));
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    for call in calls {
        assert_eq!(Client::text(&client.wait(call))["ok"], true);
    }
    let served: Vec<_> = fake
        .requests()
        .into_iter()
        .filter(|request| matches!(request["op"].as_str(), Some("open" | "discover")))
        .skip(2) // the first discovery and the holder
        .map(|request| {
            (
                request["op"].as_str().unwrap().to_owned(),
                request["target_id"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        served, expected,
        "queued calls must be served first come, first served"
    );
}

// Replaces desktop.test.ts: "all-app discovery accepts issued targets from
// other apps without granting mutation" (DIFFERENT by design): another
// application's window is a protocol violation, never a read-only target.
#[test]
fn another_applications_window_is_never_offered_even_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = read_only(
        dir.path(),
        json!({"targets":[{"target_id":"t_other","application_id":"another","label":"Other",
            "window":{"bounds":{"x":0.0,"y":0.0,"width":10.0,"height":10.0,
                "coordinate_space":if cfg!(target_os = "macos") {"desktop_points_top_left"} else {"desktop_physical_pixels"}},
                "display_ids":[],"minimized":false}}]}),
    );
    let listed = client.call("adl_targets", json!({}));
    assert_eq!(listed["targets"], json!([]), "{listed}");
    assert_eq!(listed["desktop_error"], "E_BACKEND_UNAVAILABLE");
    let open = client.open_desktop("t_other", "background_semantic");
    assert!(open["ok"] != true);
    assert_eq!(fake.count("open"), 0);
}

// Replaces desktop-visual.test.ts: "semantic replies retain the 64 KiB bound".
#[test]
fn a_semantic_reply_may_fill_but_not_exceed_the_64_kib_line_bound() {
    for (length, accepted) in [(65_536usize, true), (65_537, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (fake, mut client) =
            read_only(dir.path(), json!({"ops":{"snapshot":[{"pad_to":length}]}}));
        let session = client.open_session();
        let observed = client.observe(&session);
        if accepted {
            assert_eq!(observed["ok"], true, "{observed}");
        } else {
            assert_eq!(error_code(&observed), "E_BACKEND_UNAVAILABLE", "{observed}");
            let later = client.observe(&session);
            assert!(later["ok"] != true);
            assert_eq!(fake.launches().len(), 1);
        }
    }
}
