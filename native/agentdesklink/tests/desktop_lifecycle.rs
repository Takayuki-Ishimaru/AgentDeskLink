//! Application lifecycle (`adl_app`) contract tests against the scripted fake
//! desktop helper. Lifecycle exists on Windows and macOS only; on every other
//! platform the contract is that nothing is advertised and no helper starts.
//!
//! Each test names the Node.js test it replaces.
#![cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code, unused_imports))]

mod support;

use serde_json::{Value, json};
#[cfg(windows)]
use std::{thread, time::Duration};
use support::{Client, Fake, error_code};

fn lifecycle(dir: &std::path::Path, script: Value) -> (Fake, Client) {
    let fake = Fake::new(dir).script(script);
    let config = fake.config(json!({"lifecycle":{"enabled":true}}));
    let client = Client::launch(Some(&config), dir, Some(&fake));
    (fake, client)
}

fn app(client: &mut Client, action: &str) -> Value {
    client.call(
        "adl_app",
        json!({"application_id":"fixture","action":action}),
    )
}

fn tool_names(client: &mut Client) -> Vec<String> {
    let id = client.send("tools/list", json!({}));
    let reply = client.wait(id);
    reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

// Replaces application-lifecycle.test.ts: "Windows lifecycle stays unavailable
// ... never spawns a helper" for the platforms that have no lifecycle
// (application-lifecycle-contract.test.ts: "${platform} lifecycle stays
// unavailable and never spawns a helper").
#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn lifecycle_is_unavailable_and_never_spawns_a_helper_on_this_platform() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(dir.path(), json!({}));
    assert!(!tool_names(&mut client).contains(&"adl_app".to_owned()));
    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(
        capabilities["adapters"]["desktop"]["lifecycle"], false,
        "{capabilities}"
    );
    let wire = client.wire(
        "adl_app",
        json!({"application_id":"fixture","action":"launch"}),
    );
    assert_eq!(wire["error"]["code"], -32602, "{wire}");
    assert!(
        fake.launches().is_empty(),
        "no helper may start for lifecycle"
    );
}

// Replaces application-lifecycle.test.ts: "lifecycle is explicit opt-in and
// wrong app IDs cannot start a helper", "Engine exposes only its configured
// opted-in application and returns lifecycle state" and "lifecycle policy
// validates a strict boolean opt-in".
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn lifecycle_is_an_explicit_strict_opt_in_for_one_configured_application() {
    // Without the opt-in nothing is advertised or dispatched.
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path());
    let config = fake.config(json!({}));
    let mut client = Client::launch(Some(&config), dir.path(), Some(&fake));
    assert!(!tool_names(&mut client).contains(&"adl_app".to_owned()));
    let wire = client.wire(
        "adl_app",
        json!({"application_id":"fixture","action":"launch"}),
    );
    assert_eq!(wire["error"]["code"], -32602);
    assert!(fake.launches().is_empty());
    drop(client);

    // With it, only the configured application is offered and a wrong id never starts a helper.
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(dir.path(), json!({}));
    let listed = client.call("adl_applications", json!({}));
    assert_eq!(listed["applications"].as_array().unwrap().len(), 1);
    assert_eq!(listed["applications"][0]["application_id"], "fixture");
    assert_eq!(
        listed["applications"][0]["capabilities"],
        json!(["status", "launch", "quit"])
    );
    for wrong in ["other", "FIXTURE", "fixture ", ""] {
        let reply = client.call("adl_app", json!({"application_id":wrong,"action":"launch"}));
        assert!(
            matches!(error_code(&reply), "E_POLICY_DENIED" | "E_INVALID_ARGUMENT"),
            "{wrong:?}: {reply}"
        );
    }
    assert!(
        fake.launches().is_empty(),
        "a wrong application id must not start a helper"
    );
    drop(client);

    // The opt-in is a strict boolean.
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path());
    for value in [json!("yes"), json!(1), json!(null)] {
        let config = fake.config(json!({"lifecycle":{"enabled":value}}));
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_agentdesklink"))
            .arg("--config")
            .arg(&config)
            .current_dir(dir.path())
            .env("PATH", "")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "enabled={value} must be rejected");
    }
}

// Replaces application-lifecycle.test.ts: "native lifecycle sends only fixed
// application operation and startup flag" and "Windows lifecycle sends the
// same fixed protocol and startup flag as macOS".
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn lifecycle_sends_only_a_fixed_operation_and_the_startup_flag() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(dir.path(), json!({}));
    for action in ["status", "launch", "quit"] {
        let state = app(&mut client, action);
        assert_eq!(state["ok"], true, "{action}: {state}");
        assert_eq!(state["application_id"], "fixture");
    }
    let launches = fake.launches();
    assert_eq!(launches.len(), 1);
    let args: Vec<_> = launches[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(args.contains(&"--lifecycle-enabled"), "{args:?}");
    assert!(
        !args.contains(&"--visual-enabled"),
        "lifecycle disables desktop pixels: {args:?}"
    );
    let requests = fake.ops("application");
    assert_eq!(requests.len(), 3);
    for (request, action) in requests.iter().zip(["status", "launch", "quit"]) {
        let mut keys: Vec<_> = request.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["action", "op", "request_id"], "{request}");
        assert_eq!(request["action"], action);
    }
}

// Replaces application-lifecycle-contract.test.ts: "Windows lifecycle is
// advertised and dispatched like macOS" and windows-lifecycle-reuse.test.ts
// (native quit retires sessions, the same helper launches again).
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn lifecycle_launch_quit_and_relaunch_reuse_one_helper() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(dir.path(), json!({}));
    assert_eq!(app(&mut client, "status")["running"], false);
    let launched = app(&mut client, "launch");
    assert_eq!(
        (launched["managed"].clone(), launched["changed"].clone()),
        (json!(true), json!(true))
    );
    let again = app(&mut client, "launch");
    assert_eq!(
        (again["managed"].clone(), again["changed"].clone()),
        (json!(true), json!(false))
    );
    let quit = app(&mut client, "quit");
    assert_eq!(
        (quit["running"].clone(), quit["changed"].clone()),
        (json!(false), json!(true))
    );
    assert_eq!(app(&mut client, "quit")["changed"], false);
    // A second launch needs no second helper.
    assert_eq!(app(&mut client, "launch")["changed"], true);
    assert_eq!(fake.launches().len(), 1);
}

// Replaces application-lifecycle-contract.test.ts: "malformed lifecycle state
// closes the backend instead of trusting it".
#[cfg(windows)]
#[test]
fn an_inconsistent_lifecycle_state_closes_the_backend() {
    let cases = [
        json!({"running":false,"managed":true,"changed":false}),
        json!({"running":true,"managed":false,"changed":true}),
        json!({"running":true,"managed":true,"changed":false,"pid":42}),
        json!({"managed":true,"changed":false}),
    ];
    for state in cases {
        let dir = tempfile::tempdir().unwrap();
        let (fake, mut client) = lifecycle(
            dir.path(),
            json!({"ops":{"application":[{"result":state.clone()}]}}),
        );
        // `launch` of an unmanaged result, `quit` of a managed one and every
        // shape the contract forbids all fail closed.
        let reply = app(&mut client, "launch");
        assert_eq!(error_code(&reply), "E_WRITE_UNCERTAIN", "{state}: {reply}");
        let later = app(&mut client, "status");
        assert!(later["ok"] != true, "{state}: {later}");
        assert_eq!(
            fake.launches().len(),
            1,
            "{state}: the helper must not respawn"
        );
        assert_eq!(fake.count("application"), 1);
    }
}

// Replaces application-lifecycle-contract.test.ts: "refusing an unmanaged
// application preserves native error and later status".
#[cfg(windows)]
#[test]
fn refusing_an_unmanaged_application_keeps_the_native_error_and_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(
        dir.path(),
        json!({"ops":{"application":[{"error":{"code":"E_POLICY_DENIED"}}]}}),
    );
    let refused = app(&mut client, "quit");
    assert_eq!(error_code(&refused), "E_POLICY_DENIED", "{refused}");
    let status = app(&mut client, "status");
    assert_eq!(status["ok"], true, "{status}");
    assert_eq!(status["running"], false);
    assert_eq!(fake.launches().len(), 1);
}

// Replaces application-lifecycle.test.ts: "Windows quit closes the desktop
// session and denies its old handle while the browser session stays usable"
// (the desktop half; the browser half needs Chromium and is covered by
// `native_stdio` tests that are ignored without a browser).
#[cfg(windows)]
#[test]
fn quitting_the_application_retires_its_desktop_sessions_but_keeps_the_helper() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(dir.path(), json!({}));
    assert_eq!(app(&mut client, "launch")["changed"], true);
    let session = client.open_session();
    assert_eq!(client.observe(&session)["ok"], true);
    let before = client.call("adl_sessions", json!({}));
    assert_eq!(before["sessions"].as_array().unwrap().len(), 1);
    let quit = app(&mut client, "quit");
    assert_eq!(
        (quit["running"].clone(), quit["changed"].clone()),
        (json!(false), json!(true))
    );
    assert_eq!(
        client.call("adl_sessions", json!({}))["sessions"],
        json!([])
    );
    assert_eq!(error_code(&client.observe(&session)), "E_TARGET_NOT_FOUND");
    assert_eq!(app(&mut client, "quit")["changed"], false);
    // The same helper serves the next launch and the next session.
    assert_eq!(app(&mut client, "launch")["changed"], true);
    let next = client.open_session();
    assert_ne!(next, session);
    assert_eq!(client.observe(&next)["ok"], true);
    assert_eq!(fake.launches().len(), 1);
}

// Replaces application-lifecycle-contract.test.ts: "in-flight lifecycle ${mode}
// cancels without acquiring physical input" and application-lifecycle.test.ts:
// "Windows lifecycle cancellation after dispatch reports mayHaveExecuted and
// never touches input", "Windows lifecycle timeout after dispatch reports
// mayHaveExecuted".
#[cfg(windows)]
#[test]
fn cancelling_an_in_flight_lifecycle_call_never_touches_physical_input() {
    for action in ["launch", "status"] {
        let dir = tempfile::tempdir().unwrap();
        let (fake, mut client) = lifecycle(
            dir.path(),
            json!({"ops":{"application":[{"delay_ms":30000}]}}),
        );
        let call = client.send_call(
            "adl_app",
            json!({"application_id":"fixture","action":action}),
        );
        fake.wait_request("application", 1);
        client.cancel(call);
        // The reply of a cancelled request is dropped; the helper is stopped.
        let targets = client.call("adl_targets", json!({"surface":"desktop"}));
        assert_eq!(
            error_code(&targets),
            "E_BACKEND_UNAVAILABLE",
            "{action}: {targets}"
        );
        thread::sleep(Duration::from_millis(100));
        for event in fake.events() {
            let name = event["event"].as_str().unwrap();
            assert!(!name.starts_with("cancel_input"), "{action}: {event}");
            if name == "launch" {
                assert_ne!(
                    event["args"][0], "--release-input",
                    "{action}: no emergency release is needed"
                );
            }
        }
        assert_eq!(fake.launches().len(), 1, "{action}");
    }
}

// Replaces application-lifecycle-contract.test.ts: "concurrent lifecycle calls
// are dispatched in FIFO order" and application-lifecycle.test.ts: "Windows
// lifecycle calls are dispatched FIFO over one helper".
#[cfg(windows)]
#[test]
fn concurrent_lifecycle_calls_reach_the_helper_in_arrival_order() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = lifecycle(
        dir.path(),
        json!({"ops":{"application":[{"delay_ms":3500}]}}),
    );
    let holder = client.send_call(
        "adl_app",
        json!({"application_id":"fixture","action":"status"}),
    );
    fake.wait_request("application", 1);
    let mut calls = vec![holder];
    let order = ["launch", "status", "quit", "status", "launch", "quit"];
    for action in order {
        calls.push(client.send_call(
            "adl_app",
            json!({"application_id":"fixture","action":action}),
        ));
        thread::sleep(Duration::from_millis(250));
    }
    for call in calls {
        assert_eq!(Client::text(&client.wait(call))["ok"], true);
    }
    let served: Vec<_> = fake
        .ops("application")
        .iter()
        .map(|request| request["action"].as_str().unwrap().to_owned())
        .collect();
    let mut expected = vec!["status".to_owned()];
    expected.extend(order.iter().map(|action| (*action).to_owned()));
    assert_eq!(served, expected);
    assert_eq!(fake.launches().len(), 1);
}
