use crate::Reply;
use serde_json::{Value, json};

fn setting(action: &str, key: &str) -> Value {
    json!({ "action": action, "key": key })
}

fn action(name: &str) -> Value {
    json!({ "action": name })
}

fn runtime(key: &str, field: &str) -> Value {
    json!({ "action": "saveRuntime", "key": key, "field": field })
}

pub fn desktop_write_order(input: &Value) -> Reply {
    Ok(if input["clear"] == true {
        json!(["desktopAppId", "desktopAppPath"])
    } else {
        json!(["desktopAppPath", "desktopAppId"])
    })
}

pub fn command(input: &Value) -> Reply {
    let enabled = input["enabled"].is_boolean();
    let origins = input["origins"].as_bool() == Some(true);
    Ok(match input["type"].as_str() {
        Some("setEnabled") if enabled => setting("workspaceToggle", "enabled"),
        Some("setAutoUpdate") if enabled => setting("globalToggle", "autoUpdate"),
        Some("setCheckForUpdates") if enabled => setting("globalToggle", "checkForUpdates"),
        Some("setBrowserOrigins") if origins => action("saveOrigins"),
        Some("setBrowserResourceOrigins") if origins => action("saveResourceOrigins"),
        Some("setAllowAllBrowserOrigins") if enabled => {
            setting("grantToggle", "allowAllBrowserOrigins")
        }
        Some("setAllowAllApplications") if enabled => {
            setting("grantToggle", "allowAllApplications")
        }
        Some("setAllowLoopback") if enabled => setting("grantToggle", "allowLoopback"),
        Some("setAllowPrivateNetwork") if enabled => setting("grantToggle", "allowPrivateNetwork"),
        Some("setAllowPersonalData") if enabled => setting("grantToggle", "allowPersonalData"),
        Some("setAllowPhysicalInput") if enabled => setting("desktopToggle", "allowPhysicalInput"),
        Some("setAllowUnredactedImages") if enabled => {
            setting("desktopToggle", "allowUnredactedImages")
        }
        Some("setDesktopApp") if input["appId"] == true && input["appPath"] == true => {
            action("saveDesktopApp")
        }
        Some("browseDesktopApp") => action("browseDesktopApp"),
        Some("retryBrowserSetup") => action("retryBrowserSetup"),
        Some("useInstalledBrowser") if input["browserId"] == true => action("useInstalledBrowser"),
        Some("clearInstalledBrowser") => action("clearInstalledBrowser"),
        Some("setSessionIdleMinutes") if input["minutes"] == true => {
            runtime("sessionIdleMinutes", "minutes")
        }
        Some("setBrowserHeadless") if enabled => runtime("browserHeadless", "enabled"),
        Some("setBrowserProxyServer") if input["proxy"] == true => {
            runtime("browserProxyServer", "proxy")
        }
        Some("setBrowserProxyConnectByHostname") if enabled => {
            runtime("browserProxyConnectByHostname", "enabled")
        }
        Some("setOperationMode") => match input["mode"].as_str() {
            Some(mode @ ("read_only" | "standard" | "ask" | "all")) => {
                json!({ "action": "saveOperationMode", "mode": mode })
            }
            _ => Value::Null,
        },
        // The broker alone decides whether the named grant still exists.
        Some("revokeSiteGrant") if input["grantId"].as_str().is_some_and(grant_id) => {
            action("revokeSiteGrant")
        }
        Some("emergencyStop") => action("emergencyStop"),
        Some("resumeOperations") => action("resumeOperations"),
        Some("enableAllClients") => json!({ "action": "saveClients", "enabled": true }),
        Some("disableAllClients") => json!({ "action": "saveClients", "enabled": false }),
        Some("refreshClients") => action("refreshClients"),
        Some("checkForUpdates") => action("checkForUpdates"),
        Some("openLogs") => action("openLogs"),
        Some("openWorkspaceSettings") => action("openWorkspaceSettings"),
        Some("ready") => action("ready"),
        // The generic webview script sends what the user did, not a new
        // list: the host adds to or removes from the saved origins.
        Some("addBrowserOrigin") if input["origin"] == true => action("addOrigin"),
        Some("removeBrowserOrigin") if input["origin"] == true => action("removeOrigin"),
        Some("addBrowserResourceOrigin") if input["origin"] == true => action("addResourceOrigin"),
        Some("removeBrowserResourceOrigin") if input["origin"] == true => {
            action("removeResourceOrigin")
        }
        Some("clearDesktopApp") => action("clearDesktopApp"),
        // Presentation only: these never change a setting.
        Some("ui.language") => match input["language"].as_str() {
            Some(language @ ("ja" | "en")) => {
                json!({ "action": "uiLanguage", "language": language })
            }
            _ => Value::Null,
        },
        Some("ui.originInput") if input["origin"] == true => action("uiOriginInput"),
        Some("ui.setupDismiss") => action("uiSetupDismiss"),
        Some("ui.setupReopen") => action("uiSetupReopen"),
        Some("ui.setupGo") => match input["step"].as_str() {
            Some(step @ ("mcp" | "origin" | "tier")) => {
                json!({ "action": "uiSetupGo", "step": step })
            }
            _ => Value::Null,
        },
        _ => Value::Null,
    })
}

fn grant_id(value: &str) -> bool {
    value.len() == 36 && value.bytes().all(|ch| ch.is_ascii_hexdigit() || ch == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webview_commands_need_their_typed_fields_and_presentation_commands_are_separate() {
        for (input, expected) in [
            (
                json!({"type": "addBrowserOrigin", "origin": true}),
                json!({"action": "addOrigin"}),
            ),
            (json!({"type": "addBrowserOrigin"}), Value::Null),
            (
                json!({"type": "removeBrowserResourceOrigin", "origin": true}),
                json!({"action": "removeResourceOrigin"}),
            ),
            (
                json!({"type": "clearDesktopApp"}),
                json!({"action": "clearDesktopApp"}),
            ),
            (
                json!({"type": "ui.language", "language": "en"}),
                json!({"action": "uiLanguage", "language": "en"}),
            ),
            (
                json!({"type": "ui.language", "language": "fr"}),
                Value::Null,
            ),
            (
                json!({"type": "ui.originInput", "origin": false}),
                Value::Null,
            ),
            (
                json!({"type": "ui.setupGo", "step": "tier"}),
                json!({"action": "uiSetupGo", "step": "tier"}),
            ),
            (
                json!({"type": "ui.setupGo", "step": "enabled"}),
                Value::Null,
            ),
            (json!({"type": "ui.unknown"}), Value::Null),
            (
                json!({"type": "setEnabled", "enabled": "false"}),
                Value::Null,
            ),
            (
                json!({"type": "setEnabled", "enabled": false}),
                json!({"action": "workspaceToggle", "key": "enabled"}),
            ),
        ] {
            assert_eq!(command(&input).unwrap(), expected, "{input}");
        }
        assert_eq!(
            desktop_write_order(&json!({"clear": true})).unwrap(),
            json!(["desktopAppId", "desktopAppPath"])
        );
        assert_eq!(
            desktop_write_order(&json!({"clear": false})).unwrap(),
            json!(["desktopAppPath", "desktopAppId"])
        );
    }
}
