use crate::Reply;
use crate::panel_copy;
use serde_json::{Value, json};

mod browser;
mod clients;

const MODES: [&str; 4] = ["read_only", "standard", "ask", "all"];

fn object<'a>(input: &'a Value, key: &str) -> Option<&'a Value> {
    input.get(key).filter(|value| value.is_object())
}

/// Effective permissions when the host publishes them, else the permissions object itself.
fn effective(input: &Value) -> Option<&Value> {
    let permissions = object(input, "permissions")?;
    Some(object(permissions, "effective").unwrap_or(permissions))
}

fn is_true(value: &Value, key: &str) -> bool {
    value.get(key) == Some(&Value::Bool(true))
}

/// Effective boolean when present, otherwise the saved setting being exactly true.
fn flag(effective: Option<&Value>, settings: Option<&Value>, key: &str) -> bool {
    match effective
        .and_then(|value| value.get(key))
        .and_then(Value::as_bool)
    {
        Some(value) => value,
        None => settings.is_some_and(|value| is_true(value, key)),
    }
}

/// Nonempty string entries of browserOrigins; None when the key is absent or not an array.
fn origin_list(holder: Option<&Value>) -> Option<Vec<&str>> {
    let items = holder?.get("browserOrigins")?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| item.as_str().filter(|item| !item.is_empty()))
            .collect(),
    )
}

fn granted_origins<'a>(effective: Option<&'a Value>, settings: Option<&'a Value>) -> Vec<&'a str> {
    origin_list(effective)
        .or_else(|| origin_list(settings))
        .unwrap_or_default()
}

fn current_mode<'a>(effective: Option<&'a Value>, settings: Option<&'a Value>) -> &'a str {
    let mode = effective
        .and_then(|value| value.get("operationMode"))
        .and_then(Value::as_str);
    if mode == Some("all") || effective.is_some_and(|value| is_true(value, "allowAllOperations")) {
        return "all";
    }
    if let Some(mode) = mode.filter(|mode| MODES.contains(mode)) {
        return mode;
    }
    settings
        .and_then(|value| value.get("operationMode"))
        .and_then(Value::as_str)
        .filter(|mode| MODES.contains(mode))
        .unwrap_or("read_only")
}

/// Whether status holds a nonempty mcpError/desktopError/runtimeError string.
fn error_text(input: &Value, key: &str) -> bool {
    object(input, "status")
        .and_then(|status| status.get(key))
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
}

fn workspace_usable(input: &Value) -> bool {
    let trusted = input.get("trusted").and_then(Value::as_bool);
    let folder = input.get("hasFolder").and_then(Value::as_bool);
    trusted != Some(false) && folder != Some(false)
}

/// Mirrors the renderer's plain(): collapse " / " separators into "/".
fn plain(value: &str) -> String {
    value.replace(" / ", "/")
}

fn site_name(origin: &str) -> String {
    let name = plain(origin);
    let name = match name.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("https://") => &name[8..],
        _ => name.as_str(),
    };
    name.strip_suffix('/').unwrap_or(name).to_owned()
}

fn summary_state(
    input: &Value,
    settings: Option<&Value>,
    origins: &[&str],
    all_origins: bool,
    mode: &str,
) -> Value {
    if input.get("stopped") == Some(&Value::Bool(true)) {
        return json!("stopped");
    }
    let Some(settings) = settings else {
        return Value::Null;
    };
    if !settings.get("enabled").is_some_and(Value::is_boolean) {
        return Value::Null;
    }
    if !workspace_usable(input) {
        return json!("unavailable");
    }
    if !is_true(settings, "enabled") {
        return json!("disabled");
    }
    if error_text(input, "mcpError") {
        return json!("error");
    }
    if origins.is_empty() && !all_origins {
        return json!("noOrigins");
    }
    json!(mode)
}

/// Grant keys lit right now, in the order the old renderer listed them.
fn extra_grants(
    input: &Value,
    effective: Option<&Value>,
    settings: Option<&Value>,
) -> (Vec<&'static str>, String) {
    if input.get("stopped") == Some(&Value::Bool(true))
        || !workspace_usable(input)
        || !settings.is_some_and(|value| is_true(value, "enabled"))
        || error_text(input, "mcpError")
    {
        return (Vec::new(), String::new());
    }
    let app = effective
        .and_then(|value| value.get("desktopAppId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut keys: Vec<&'static str> = Vec::new();
    if flag(effective, settings, "allowAllApplications") {
        keys.push("allowAllApplications");
    } else if !app.is_empty() {
        keys.push("app");
    }
    for key in [
        "allowPhysicalInput",
        "allowUnredactedImages",
        "allowLoopback",
        "allowPrivateNetwork",
        "allowPersonalData",
    ] {
        if flag(effective, settings, key) {
            keys.push(key);
        }
    }
    (keys, plain(app))
}

fn setup_state(
    effective: Option<&Value>,
    settings: Option<&Value>,
    origins: &[&str],
    all_origins: bool,
    mode: &str,
) -> Value {
    json!({
        "known": settings.is_some() || effective.is_some(),
        "mcp": settings.is_some_and(|value| is_true(value, "enabled")),
        "origin": all_origins || !origins.is_empty(),
        "tier": settings.is_some_and(|value| {
            mode != "read_only" || is_true(value, "operationModeConfirmed")
        }),
    })
}

fn groups_state(input: &Value, effective: Option<&Value>, settings: Option<&Value>) -> Value {
    let reasons = effective
        .and_then(|value| value.get("reasons"))
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    let saved = settings.unwrap_or(&Value::Null);
    json!({
        "reasons": reasons,
        "grants": flag(effective, settings, "allowLoopback")
            || flag(effective, settings, "allowPrivateNetwork")
            || flag(effective, settings, "allowPersonalData"),
        "desktop": is_true(saved, "allowPhysicalInput")
            || is_true(saved, "allowUnredactedImages")
            || error_text(input, "desktopError"),
        "runtime": error_text(input, "runtimeError"),
    })
}

pub fn project(input: &Value) -> Reply {
    let effective = effective(input);
    let settings = object(input, "settings");
    let origins = granted_origins(effective, settings);
    let all_origins = flag(effective, settings, "allowAllBrowserOrigins");
    let mode = current_mode(effective, settings);
    let (extra, app) = extra_grants(input, effective, settings);
    let sites: Vec<_> = origins
        .iter()
        .take(2)
        .map(|origin| site_name(origin))
        .collect();
    let more_sites = origins.len().saturating_sub(2);
    let summary = summary_state(input, settings, &origins, all_origins, mode);
    let summary_text = summary
        .as_str()
        .map(|mode| panel_copy::summary(mode, all_origins, &sites, more_sites));
    let standing_grant_text = (summary == "ask").then(panel_copy::standing_grant_text);
    let extra_text = panel_copy::extra(&extra, &app);
    Ok(json!({
        "summary": summary,
        "summaryText": summary_text,
        "standingGrantText": standing_grant_text,
        "extraText": extra_text,
        "allOrigins": all_origins,
        "sites": sites,
        "moreSites": more_sites,
        "extra": extra,
        "app": app,
        "setup": setup_state(effective, settings, &origins, all_origins, mode),
        "groups": groups_state(input, effective, settings),
        "browser": browser::project(input),
        "clients": clients::project(input),
    }))
}
