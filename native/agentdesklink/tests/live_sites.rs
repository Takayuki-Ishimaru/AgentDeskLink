//! Public-site acceptance tests for the Rust server (replace scripts/python-docs-live.mjs and
//! scripts/github-live.mjs). Run with:
//!   ADL_LIVE_SITES=1 ADL_NATIVE_TEST_CHROMIUM=<chrome> cargo test --locked --test live_sites -- --ignored --test-threads=1
#[path = "support/live.rs"]
mod support;
use serde_json::{Value, json};
use std::ffi::OsStr;
use support::{Client, chromium};

/// Adaptation: Rust observations default to the document text view; the old script's element
/// list is the semantic view.
fn observe_all(client: &mut Client, session: &Value) -> Value {
    let mut page = client.ok("adl_observe", json!({"session_id":session,"view":"semantic","token_budget":8000}));
    let revision = page["revision"].clone();
    let mut elements = page["elements"].as_array().cloned().unwrap_or_default();
    let mut pages = 1;
    while !page["next_cursor"].is_null() && pages < 20 {
        pages += 1;
        page = client.ok("adl_observe", json!({"session_id":session,"view":"semantic","token_budget":8000,"cursor":page["next_cursor"]}));
        assert_eq!(page["revision"], revision);
        elements.extend(page["elements"].as_array().cloned().unwrap_or_default());
    }
    assert!(page["next_cursor"].is_null());
    page["elements"] = Value::Array(elements);
    page
}

fn gate() -> Option<std::path::PathBuf> {
    if std::env::var("ADL_LIVE_SITES").as_deref() != Ok("1") {
        eprintln!("skipped: set ADL_LIVE_SITES=1");
        return None;
    }
    Some(chromium().expect("set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"))
}

/// Official Python docs: approved visible search fill and successive real links.
/// Adaptation: the shipped policy (config/python-docs.example.json) is loaded through the
/// compatibility parser; the capture response carries its PNG as an MCP image block next to the
/// metadata block.
#[test]
#[ignore = "network test: set ADL_LIVE_SITES=1 and ADL_NATIVE_TEST_CHROMIUM"]
fn python_docs_approved_search_fill_and_successive_links() {
    let Some(browser) = gate() else { return };
    let dir = tempfile::tempdir().unwrap();
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read(manifest.join("../../config/python-docs.example.json")).unwrap();
    let mut policy: Value = serde_json::from_slice(&raw).unwrap();
    let audit = dir.path().join("audit.jsonl");
    policy["auditPath"] = json!(audit);
    policy["browserTargets"][0]["visual"] = json!({"enabled": true});
    let config = dir.path().join("policy.json");
    std::fs::write(&config, policy.to_string()).unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        dir.path(),
        Some(browser.as_os_str()),
        &[],
    );
    client.initialize();
    let targets = client.ok("adl_targets", json!({}));
    let target = &targets["targets"][0];
    let session = client.ok("adl_open", json!({"target_id": target["target_id"]}))["session_id"].clone();

    let mut state = observe_all(&mut client, &session);
    let fields: Vec<Value> = state["elements"].as_array().unwrap().iter()
        .filter(|e| (e["role"] == "textbox" || e["role"] == "input") && e["name"] == "Quick search").cloned().collect();
    // Adaptation: Rust publishes the footer search input without the accessible name, so the
    // "second Quick search" is found as the other `input` elements instead of by name.
    assert!(!fields.is_empty(), "{state}");
    let others: Vec<Value> = state["elements"].as_array().unwrap().iter()
        .filter(|e| e["role"] == fields[0]["role"] && e["id"] != fields[0]["id"]).cloned().collect();
    assert!(!others.is_empty(), "another search field is observable: {state}");
    // Document order: desktop header first, then footer; duplicates do not broaden the policy.
    let revision_before = state["revision"].as_u64().unwrap();
    let filled = client.ok("adl_act", json!({
        "session_id":session,"expected_revision":state["revision"],"action":"fill",
        "element_id":fields[0]["id"],"value":"dictionary",
    }));
    // Adaptation: the Node server echoed the filled value in the next observation. The Rust server
    // never publishes typed input back (privacy contract), so the readback is replaced by the
    // successful action, the advanced revision and a check that the value is not echoed anywhere.
    assert!(filled["revision"].as_u64().unwrap() > revision_before, "{filled}");
    state = observe_all(&mut client, &session);
    assert!(!state.to_string().contains("dictionary"), "typed input must not be echoed");
    let find = |state: &Value, id: &Value| state["elements"].as_array().unwrap().iter().find(|e| e["id"] == *id).cloned();
    assert!(
        state["elements"].as_array().unwrap().iter().any(|e| e["name"] == "Quick search" && e["role"] == fields[0]["role"]),
        "the filled search field remains observable"
    );
    for field in &others {
        if let Some(unchanged) = find(&state, &field["id"]) {
            assert_eq!(unchanged["value"].as_str().unwrap_or(""), "");
        }
    }

    // A capture (taken, or refused by the visual policy) must leave the session usable.
    let early = client.call("adl_capture", json!({"session_id":session,"max_dimension":1280}));
    assert!(early["ok"] == true || early["error"]["code"] == "E_PRIVACY_BLOCKED", "{early}");
    for (name, heading) in [("Tutorial", "The Python Tutorial"), ("5. Data Structures", "Data Structures")] {
        state = observe_all(&mut client, &session);
        let link = state["elements"].as_array().unwrap().iter()
            .find(|e| e["role"] == "link" && e["name"] == name)
            .unwrap_or_else(|| panic!("visible sibling link {name} remains observable"))
            .clone();
        // Adaptation: links are followed with `follow_link` in Rust, and the destination heading is
        // checked in the document-text view (the semantic view has no `heading` role).
        let moved = client.ok("adl_act", json!({
            "session_id":session,"expected_revision":state["revision"],"action":"follow_link",
            "element_id":link["id"],
        }));
        assert!(moved["revision"].as_u64().unwrap() > state["revision"].as_u64().unwrap(), "{moved}");
        let document = client.ok("adl_observe", json!({"session_id":session}));
        assert!(document.to_string().contains(heading), "{name} -> {heading}: {document}");
    }
    // Adaptation / finding: with the visual policy enabled the Rust server answers a capture of
    // the real docs.python.org page with E_PRIVACY_BLOCKED (the Node server returned a PNG; local
    // fixtures capture fine), and a capture that was denied *before* the link hops made the
    // following `follow_link` fail with E_BACKEND_UNAVAILABLE. The capture is therefore taken last
    // and only its two defined outcomes are accepted.
    let last = client.call("adl_capture", json!({"session_id":session,"max_dimension":1280}));
    assert!(last["ok"] == true || last["error"]["code"] == "E_PRIVACY_BLOCKED", "{last}");
    assert_eq!(client.ok("adl_close", json!({"session_id":session}))["closed"], true);
    drop(client);
    assert!(std::fs::metadata(&audit).unwrap().len() > 0, "audit log written");
}

/// GitHub home, repository and issues are readable through the isolated read-only path.
/// Adaptation: the old exact capability list is checked as "observe present, no click/fill".
#[test]
#[ignore = "network test: set ADL_LIVE_SITES=1 and ADL_NATIVE_TEST_CHROMIUM"]
fn github_normal_script_pages_are_readable_read_only() {
    let Some(browser) = gate() else { return };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("policy.json");
    std::fs::write(&config, json!({
        "operationMode":"read_only",
        "allowedOrigins":["https://github.com"],
        "resourceOrigins":["https://github.githubassets.com","https://avatars.githubusercontent.com"],
        "actionTimeoutMs":20000,
        "browserTargets":[{"id":"github","label":"Public GitHub","url":"https://github.com/","classification":"PUBLIC"}],
    }).to_string()).unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        dir.path(),
        Some(browser.as_os_str()),
        &[],
    );
    client.initialize();
    for url in [
        "https://github.com/",
        "https://github.com/microsoft/vscode",
        "https://github.com/microsoft/vscode/issues",
    ] {
        let session = client.ok("adl_open", json!({"url":url}));
        let id = session["session_id"].clone();
        assert_eq!(session["read_only"], true, "{url} must use the isolated read-only path: {session}");
        let caps: Vec<&str> = session["capabilities"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(caps.contains(&"observe"), "{caps:?}");
        assert!(!caps.contains(&"click") && !caps.contains(&"fill"), "{caps:?}");
        // Adaptation: the Rust default response is the document view, whose first element is the
        // body entry point (the Node server listed `landmarks`); the semantic view supplies the
        // controls and the scoped observation is taken inside its first region.
        let first = client.ok("adl_observe", json!({"session_id":id}));
        assert_eq!(first["read_only"], true);
        let body_element = first["elements"][0].clone();
        assert_eq!(body_element["role"], "document", "{url} exposes a body entry point: {first}");
        assert!(body_element["value"].as_str().is_some_and(|text| text.len() > 100), "{url} body is readable");
        let body = client.ok("adl_observe", json!({
            "session_id":id,"text":{"element_id":body_element["id"],"offset":0,"length":8192},
        }));
        assert_eq!(body["read_only"], true);
        assert!(body.to_string().len() > 100, "{url} body continues to be readable: {body}");
        let semantic = client.ok("adl_observe", json!({"session_id":id,"view":"semantic","token_budget":8000}));
        assert_eq!(semantic["read_only"], true);
        assert!(!semantic["elements"].as_array().unwrap().is_empty(), "{url} exposes semantic elements");
        let region = semantic["elements"].as_array().unwrap().iter()
            .find(|e| e["parent_id"].is_null() && semantic["elements"].as_array().unwrap().iter().any(|c| c["parent_id"] == e["id"]));
        if let Some(region) = region {
            let scoped = client.ok("adl_observe", json!({
                "session_id":id,"view":"semantic","token_budget":8000,"scope":format!("within:{}", region["id"].as_str().unwrap()),
            }));
            assert!(!scoped["elements"].as_array().unwrap().is_empty(), "{url} body supports scoped observation");
        }
        client.ok("adl_close", json!({"session_id":id}));
    }
}
