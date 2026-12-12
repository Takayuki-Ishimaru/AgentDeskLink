//! What the native desktop path says about itself and why it refused: the adapter, tier and
//! platform limits in `adl_capabilities`, the distinct accessibility-stack failure, the reason of
//! each standard-tier refusal and the session startup record. They drive the real MCP stdio
//! server against the scripted fake helper in `tests/support` and run on Windows and Linux; no
//! test touches the real desktop.
//!
//! Each test names the Node.js test it replaces.

mod support;

use serde_json::{Value, json};
use support::{Broker, Client, Fake, error_code};

const GUIDANCE_PACKAGES: &str = "python3-gi, gir1.2-atspi-2.0 and at-spi2-core";

fn launch(dir: &std::path::Path, mode: &str, script: Value) -> (Fake, Client) {
    let fake = Fake::new(dir).script(script);
    let config = fake.config(json!({"operationMode":mode}));
    let client = Client::launch(Some(&config), dir, Some(&fake));
    (fake, client)
}

fn adapter_name() -> &'static str {
    if cfg!(windows) {
        "windows_uia_probe_required"
    } else if cfg!(target_os = "macos") {
        "macos_ax_probe_required"
    } else {
        "linux_atspi_probe_required"
    }
}

fn click(session: &str, revision: &Value, id: &str) -> Value {
    json!({"action":"click","session_id":session,"expected_revision":revision,"element_id":id})
}

fn is_free_of_paths(value: &Value, dir: &std::path::Path) {
    let text = value.to_string();
    let dir = dir.to_string_lossy().replace('\\', "\\\\");
    assert!(!text.contains(&dir), "a path leaked: {text}");
    assert!(!text.contains("helper-script"), "a path leaked: {text}");
}

// Replaces desktop.test.ts / native-tier.test.ts: the capabilities names the desktop adapter and the
// tier ("Engine reports the adapter...", "standard tier ... operationMode standard/ask permits
// ordinary actions") and linux-desktop.test.ts: "Engine on linux reports the AT-SPI adapter ... and
// marks unsupported features".
#[test]
fn capabilities_name_the_adapter_the_tier_and_what_the_platform_cannot_do() {
    for (mode, tier, mutations) in [
        ("read_only", "read_only", false),
        ("standard", "standard", true),
        // Without the approval host `ask` has nobody to ask, so the server runs it read-only.
        ("ask", "read_only", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (_fake, mut client) = launch(dir.path(), mode, json!({}));
        let caps = client.call("adl_capabilities", json!({}));
        let desktop = &caps["adapters"]["desktop"];
        assert_eq!(desktop["adapter"], adapter_name(), "{mode}: {caps}");
        assert_eq!(desktop["tier"], tier, "{mode}");
        assert_eq!(desktop["available"], true);
        assert_eq!(desktop["mutations"], mutations, "{mode}");
        assert_eq!(desktop["platform"], std::env::consts::OS);
        assert_eq!(desktop["approval_available"], false, "{mode}: no broker is attached");
        assert!(desktop.get("unavailable").is_none(), "{mode}: {desktop}");
        let limitations = desktop["limitations"].as_array().unwrap();
        assert!(!limitations.is_empty());
        if mode == "standard" {
            assert!(
                limitations
                    .iter()
                    .any(|text| text.as_str().unwrap().contains("operationMode standard/ask permits ordinary actions")),
                "{limitations:?}"
            );
        }
        let unsupported: Vec<_> = caps["platform_unsupported"]
            .as_array()
            .unwrap()
            .iter()
            .map(|feature| feature.as_str().unwrap())
            .collect();
        assert_eq!(desktop["platform_unsupported"], caps["platform_unsupported"]);
        if cfg!(target_os = "linux") {
            assert_eq!(
                unsupported,
                ["physical_input", "interactive_desktop", "desktop_capture", "lifecycle"]
            );
            assert!(
                limitations.iter().any(|text| {
                    let text = text.as_str().unwrap();
                    text.contains("AT-SPI2") && text.contains("platform_unsupported")
                }),
                "{limitations:?}"
            );
            assert_eq!(desktop["lifecycle_platform_supported"], false);
        } else {
            assert!(unsupported.is_empty(), "{unsupported:?}");
        }
        is_free_of_paths(&caps, dir.path());
    }
}

// Replaces native-tier.test.ts: "ask tier" capabilities (approvals available only with the host).
#[test]
fn the_ask_tier_reports_its_approval_host() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::start();
    let fake = Fake::new(dir.path());
    let config = fake.config(json!({"operationMode":"ask"}));
    let env = broker.env();
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut client = Client::launch_with(Some(&config), dir.path(), Some(&fake), &env);
    let caps = client.call("adl_capabilities", json!({}));
    let desktop = &caps["adapters"]["desktop"];
    assert_eq!(desktop["tier"], "ask", "{caps}");
    assert_eq!(desktop["approval_available"], true);
    assert_eq!(desktop["mutations"], true);
    assert_eq!(caps["operation_mode"], "ask");
}

// Replaces desktop.test.ts: capabilities without a desktop adapter report it unavailable.
#[test]
fn a_server_without_a_desktop_grant_says_why_it_has_no_adapter() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::launch(None, dir.path(), None);
    let caps = client.call("adl_capabilities", json!({}));
    let desktop = &caps["adapters"]["desktop"];
    assert_eq!(desktop["available"], false, "{caps}");
    assert_eq!(desktop["adapter"], "unavailable");
    assert_eq!(desktop["tier"], "none");
    assert_eq!(desktop["unavailable"]["reason"], "desktop_not_configured");
    assert!(
        desktop["unavailable"]["reason_message"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );
}

// Replaces linux-desktop.test.ts: "missing AT-SPI prerequisites surface a specific installation
// reason without a helper restart" (and the capabilities reason text).
#[test]
fn a_missing_accessibility_stack_names_its_installation_steps_and_is_not_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut fake, mut client) = launch(
        dir.path(),
        "standard",
        json!({"ops":{"discover":[{"error":{"code":"E_ATSPI_UNAVAILABLE"},"repeat":true}]}}),
    );
    for _ in 0..2 {
        let failed = client.call("adl_targets", json!({"surface":"desktop"}));
        assert_eq!(error_code(&failed), "E_BACKEND_UNAVAILABLE", "{failed}");
        let error = &failed["error"];
        assert_eq!(error["reason"], "linux_accessibility_unavailable");
        let message = error["safe_message"].as_str().unwrap();
        assert!(message.contains(GUIDANCE_PACKAGES), "{message}");
        assert!(message.contains("toolkit-accessibility"), "{message}");
        assert_eq!(error["reason_message"], error["safe_message"]);
        assert_eq!(error["retryable"], false);
        is_free_of_paths(&failed, dir.path());
    }
    assert_eq!(fake.launches().len(), 1, "the helper keeps answering; no respawn per failure");
    assert_eq!(fake.count("discover"), 2);

    // The next capabilities names the missing backend with the same guidance.
    let caps = client.call("adl_capabilities", json!({}));
    let missing = &caps["adapters"]["desktop"]["unavailable"];
    assert_eq!(missing["reason"], "linux_accessibility_unavailable", "{caps}");
    assert!(missing["reason_message"].as_str().unwrap().contains(GUIDANCE_PACKAGES));

    // A listing across both surfaces keeps the browser rows and reports the desktop reason beside them.
    let listed = client.call("adl_targets", json!({}));
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(listed["desktop_error"], "E_BACKEND_UNAVAILABLE");
    assert_eq!(listed["desktop_error_reason"], "linux_accessibility_unavailable");
    assert!(
        listed["desktop_error_message"]
            .as_str()
            .unwrap()
            .contains(GUIDANCE_PACKAGES)
    );

    // Once the prerequisites are installed the same helper answers and the report clears.
    fake.update(json!({"ops":{"discover":[]}}));
    let target = client.first_target();
    assert!(target.starts_with("t_") || target.starts_with("t-"));
    let caps = client.call("adl_capabilities", json!({}));
    assert!(caps["adapters"]["desktop"].get("unavailable").is_none(), "{caps}");
    assert_eq!(fake.launches().len(), 1);
}

// Replaces desktop.test.ts / linux-desktop.test.ts: other backend failures are not mistaken for a
// missing accessibility stack.
#[test]
fn other_helper_failures_carry_no_accessibility_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (_fake, mut client) = launch(
        dir.path(),
        "standard",
        json!({"ops":{"discover":[{"error":{"code":"E_BACKEND_UNAVAILABLE"}}]}}),
    );
    let failed = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(error_code(&failed), "E_BACKEND_UNAVAILABLE");
    assert!(failed["error"].get("reason").is_none(), "{failed}");
    let caps = client.call("adl_capabilities", json!({}));
    assert!(caps["adapters"]["desktop"].get("unavailable").is_none());
}

// Replaces native-tier.test.ts: "standard tier on Windows and macOS: ordinary actions run,
// consequential and sensitive controls are refused with specific reasons, read_only is
// observe-only" (and the Linux equivalent).
#[test]
fn standard_tier_refusals_are_told_apart_by_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = launch(
        dir.path(),
        "standard",
        json!({"elements":[
            {"id":"e_ok","role":"button","name":"OK","enabled":true},
            {"id":"e_off","role":"button","name":"Disabled","enabled":false},
            {"id":"e_pwd","role":"textbox","name":"Password","enabled":true,"sensitive":true}],
        "ops":{"act":[
            {"error":{"code":"E_APPROVAL_REQUIRED"}},
            {"error":{"code":"E_PRIVACY_BLOCKED"}}]}}),
    );
    let session = client.open_session();
    let observed = client.observe(&session);
    let revision = observed["revision"].clone();

    let disabled = client.call("adl_act", click(&session, &revision, "e_off"));
    assert_eq!(error_code(&disabled), "E_POLICY_DENIED", "{disabled}");
    assert_eq!(disabled["error"]["reason"], "control_disabled");
    let sensitive = client.call("adl_act", click(&session, &revision, "e_pwd"));
    assert_eq!(error_code(&sensitive), "E_POLICY_DENIED", "{sensitive}");
    assert_eq!(sensitive["error"]["reason"], "sensitive_control");
    assert_eq!(fake.count("act"), 0, "engine-side refusals never reach the helper");

    // The helper's own verdicts keep their codes and say why.
    let consequential = client.call("adl_act", click(&session, &revision, "e_ok"));
    assert_eq!(error_code(&consequential), "E_APPROVAL_REQUIRED", "{consequential}");
    assert_eq!(consequential["error"]["reason"], "consequential_operation");
    assert_eq!(
        consequential["error"]["workspace_setting"],
        "agentdesklink.operationMode"
    );
    assert_eq!(consequential["error"]["retryable"], false);
    let observed = client.observe(&session);
    let private = client.call("adl_act", click(&session, &observed["revision"], "e_ok"));
    assert_eq!(error_code(&private), "E_PRIVACY_BLOCKED", "{private}");
    assert_eq!(private["error"]["reason"], "sensitive_control");
    assert_eq!(fake.count("act"), 2);

    // The three reasons differ from each other and none names a value or a path.
    let reasons: std::collections::BTreeSet<_> = [&disabled, &sensitive, &consequential]
        .iter()
        .map(|reply| reply["error"]["reason"].as_str().unwrap())
        .collect();
    assert_eq!(reasons.len(), 3);
    for reply in [&disabled, &sensitive, &consequential, &private] {
        is_free_of_paths(reply, dir.path());
        assert!(!reply.to_string().contains("hunter2"));
    }
}

// Replaces native-tier.test.ts: "read_only names the setting for every control, never an approval or
// privacy reason that suggests another way in", and "windows helper without verified
// autofocusing_disabled exposes no mutation capabilities".
#[test]
fn read_only_names_the_setting_for_every_control_and_a_missing_focus_guard_is_not_a_grant_problem() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, mut client) = launch(
        dir.path(),
        "read_only",
        json!({"elements":[
            {"id":"e_ok","role":"button","name":"OK","enabled":true},
            {"id":"e_off","role":"button","name":"Disabled","enabled":false},
            {"id":"e_pwd","role":"textbox","name":"Password","enabled":true,"sensitive":true}]}),
    );
    let session = client.open_session();
    let observed = client.observe(&session);
    for id in ["e_ok", "e_off", "e_pwd"] {
        let refused = client.call("adl_act", click(&session, &observed["revision"], id));
        assert_eq!(error_code(&refused), "E_POLICY_DENIED", "{id}: {refused}");
        assert_eq!(refused["error"]["reason"], "desktop_operation_not_granted", "{id}");
        assert_eq!(refused["error"]["workspace_setting"], "agentdesklink.operationMode");
        is_free_of_paths(&refused, dir.path());
    }
    assert_eq!(fake.count("act"), 0);

    // Standard tier, but the helper does not confirm its focus guarantee: the setting is already
    // right, so the reason must not tell the caller to change it.
    let dir = tempfile::tempdir().unwrap();
    let key = if cfg!(windows) { "autofocusing_disabled" } else { "focus_control" };
    let (fake, mut client) = launch(dir.path(), "standard", json!({"discover":{(key):null}}));
    let session = client.open_session();
    let observed = client.observe(&session);
    let refused = client.call("adl_act", click(&session, &observed["revision"], "e_ok"));
    assert_eq!(error_code(&refused), "E_POLICY_DENIED", "{refused}");
    assert_eq!(refused["error"]["reason"], "desktop_mutations_unavailable");
    assert!(refused["error"].get("workspace_setting").is_none(), "{refused}");
    assert_eq!(fake.count("act"), 0);
}

// Replaces desktop.test.ts: a lost focus closes the session with its own reason.
#[test]
fn a_focus_change_reported_by_the_helper_has_its_own_reason() {
    let dir = tempfile::tempdir().unwrap();
    let (_fake, mut client) = launch(
        dir.path(),
        "standard",
        json!({"ops":{"act":[{"error":{"code":"E_FOCUS_CHANGED"}}]}}),
    );
    let session = client.open_session();
    let observed = client.observe(&session);
    let refused = client.call("adl_act", click(&session, &observed["revision"], "e_ok"));
    assert_eq!(error_code(&refused), "E_FOCUS_CHANGED", "{refused}");
    assert_eq!(refused["error"]["reason"], "desktop_focus_changed");
}

// Replaces linux-desktop.test.ts: capture and lifecycle on Linux are `platform_unsupported`; this
// platform's other features keep their own reasons.
#[test]
fn unsupported_features_say_they_are_platform_unsupported_on_linux() {
    if !cfg!(target_os = "linux") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (_fake, mut client) = launch(dir.path(), "standard", json!({}));
    let session = client.open_session();
    // The tools of the unsupported features are not even listed, as capabilities says.
    let tools = client.send("tools/list", json!({}));
    let tools = client.wait(tools);
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    for hidden in ["adl_capture", "adl_record", "adl_app", "adl_prepare_input", "adl_gesture"] {
        assert!(!names.contains(&hidden), "{hidden} is listed on Linux");
    }
    let _ = &session;
    let target = client.first_target();
    let interactive = client.call(
        "adl_open",
        json!({"target_id":target,"mode":"interactive_desktop"}),
    );
    assert_eq!(error_code(&interactive), "E_UNSUPPORTED_ACTION", "{interactive}");
    assert_eq!(interactive["error"]["reason"], "platform_unsupported");
}

// Replaces startup-diagnostics.test.ts: "startup diagnostics record first-attempt success and stage
// failures without a hidden retry" and "concurrent attempts count only finished failures and
// preserve the first started attempt" (end to end through adl_open).
#[test]
fn session_startup_records_attempts_with_the_first_attempts_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let (_fake, mut client) = launch(dir.path(), "standard", json!({}));
    let caps = client.call("adl_capabilities", json!({}));
    let sessions = &caps["startup"]["sessions"];
    assert_eq!(sessions["attempts"], 0, "{caps}");
    assert!(sessions.get("first_attempt_succeeded").is_none());
    assert!(sessions.get("last").is_none());

    // A refused request (an unissued target) is a failed attempt and the first one.
    let target = client.first_target();
    let forged = client.open_desktop("t_forged", "background_semantic");
    assert_eq!(error_code(&forged), "E_TARGET_NOT_FOUND");
    // A malformed request never reached an adapter: it is not an attempt.
    let malformed = client.call("adl_open", json!({"target_id":target,"unknown":1}));
    assert_eq!(error_code(&malformed), "E_INVALID_ARGUMENT");
    let sessions = client.call("adl_capabilities", json!({}))["startup"]["sessions"].clone();
    assert_eq!(sessions["attempts"], 1, "{sessions}");
    assert_eq!(sessions["failed"], 1);
    assert_eq!(sessions["first_attempt_succeeded"], false);
    assert_eq!(sessions["last"]["outcome"], "failed");
    assert_eq!(sessions["last"]["failed_stage"], "adapter_open");

    let opened = client.open_desktop(&target, "background_semantic");
    assert_eq!(opened["ok"], true, "{opened}");
    let sessions = client.call("adl_capabilities", json!({}))["startup"]["sessions"].clone();
    assert_eq!(sessions["attempts"], 2);
    assert_eq!(sessions["successful"], 1);
    assert_eq!(sessions["failed"], 1);
    assert_eq!(sessions["running"], 0);
    assert_eq!(sessions["first_attempt_succeeded"], false, "the first attempt's verdict stays");
    assert_eq!(sessions["last"]["outcome"], "succeeded");
    assert!(sessions["last"]["stages_ms"]["adapter_open"].is_u64());
    assert!(sessions["last"].get("failed_stage").is_none());
    // Counters, stage names and durations only: no target, no id, no path.
    let text = sessions.to_string();
    assert!(!text.contains(&target) && !text.contains("fixture"), "{text}");
    is_free_of_paths(&sessions, dir.path());
}

#[test]
fn a_successful_first_open_is_recorded_as_such() {
    let dir = tempfile::tempdir().unwrap();
    let (_fake, mut client) = launch(dir.path(), "read_only", json!({}));
    client.open_session();
    let sessions = client.call("adl_capabilities", json!({}))["startup"]["sessions"].clone();
    assert_eq!(sessions["attempts"], 1);
    assert_eq!(sessions["first_attempt_succeeded"], true, "{sessions}");
    assert_eq!(sessions["failed"], 0);
}
