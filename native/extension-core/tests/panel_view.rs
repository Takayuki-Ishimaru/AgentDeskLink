use adl_extension_core::dispatch;
use serde_json::{Value, json};

fn view(input: Value) -> Value {
    let response: Value =
        serde_json::from_slice(&dispatch(19, input.to_string().as_bytes())).unwrap();
    assert_eq!(response.get("error"), None);
    response["result"].clone()
}

#[test]
fn summary_precedence_keeps_unavailable_permissions_out_of_the_view() {
    for (input, expected) in [
        (json!({"stopped": true, "trusted": false}), json!("stopped")),
        (json!({"trusted": false}), Value::Null),
        (
            json!({"trusted": false, "settings": {"enabled": false}, "status": {"mcpError": "broken"}}),
            json!("unavailable"),
        ),
        (
            json!({"settings": {"enabled": false}, "status": {"mcpError": "broken"}}),
            json!("disabled"),
        ),
        (
            json!({"settings": {"enabled": true}, "status": {"mcpError": "broken"}}),
            json!("error"),
        ),
        (json!({"settings": {"enabled": true}}), json!("noOrigins")),
    ] {
        let out = view(input);
        assert_eq!(out["summary"], expected);
        assert_eq!(out["extra"], json!([]));
    }
}

#[test]
fn takes_effective_origins_and_mode_over_saved_settings() {
    let out = view(json!({
        "settings": {"enabled": true, "operationMode": "ask", "browserOrigins": ["https://saved.test"], "allowPhysicalInput": true},
        "permissions": {"effective": {
            "browserOrigins": [null, "HtTpS://alpha.test/", "", "http://beta.test", "https://gamma.test/"],
            "allowAllOperations": true, "allowPhysicalInput": false, "desktopAppId": "tool / app", "allowLoopback": true
        }},
        "status": {"runtimeError": "invalid runtime"}
    }));
    assert_eq!(out["summary"], json!("all"));
    assert_eq!(out["sites"], json!(["alpha.test", "http://beta.test"]));
    assert_eq!(out["moreSites"], json!(1));
    assert_eq!(out["extra"], json!(["app", "allowLoopback"]));
    assert_eq!(out["app"], json!("tool/app"));
    assert_eq!(
        out["setup"],
        json!({"known":true, "mcp":true, "origin":true, "tier":true})
    );
    assert_eq!(
        out["groups"],
        json!({"reasons":false, "grants":true, "desktop":true, "runtime":true})
    );
}

#[test]
fn empty_effective_values_override_saved_grants_and_confirmed_read_only_completes_setup() {
    let out = view(json!({
        "settings": {"enabled": true, "operationModeConfirmed": true, "allowAllBrowserOrigins": true,
                     "browserOrigins": ["https://saved.test"], "allowPersonalData": true},
        "permissions": {"browserOrigins": [], "allowAllBrowserOrigins": false, "reasons": ["denied"],
                        "allowAllApplications": true, "desktopAppId": "ignored", "allowUnredactedImages": true},
        "status": {"desktopError": "not found"}
    }));
    assert_eq!(out["summary"], json!("noOrigins"));
    assert_eq!(out["allOrigins"], false);
    assert_eq!(out["sites"], json!([]));
    assert_eq!(
        out["extra"],
        json!([
            "allowAllApplications",
            "allowUnredactedImages",
            "allowPersonalData"
        ])
    );
    assert_eq!(
        out["setup"],
        json!({"known":true, "mcp":true, "origin":false, "tier":true})
    );
    assert_eq!(
        out["groups"],
        json!({"reasons":true, "grants":true, "desktop":true, "runtime":false})
    );
}

#[test]
fn uses_root_permissions_when_effective_is_missing_or_invalid() {
    let out = view(json!({
        "settings": {"enabled": true, "operationMode": "ask"},
        "permissions": {"effective": false, "browserOrigins": [null, "https://valid.test/"]},
        "status": {"mcpError": ""}
    }));
    assert_eq!(out["summary"], json!("ask"));
    assert_eq!(out["sites"], json!(["valid.test"]));
    assert_eq!(out["moreSites"], json!(0));
}
