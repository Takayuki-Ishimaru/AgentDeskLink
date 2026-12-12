use super::{Reply, request_string};
use serde_json::{Value, json};

struct Client {
    id: &'static str,
    name: &'static str,
    extension: Option<&'static str>,
    executable: Option<&'static str>,
    bundle: Option<&'static str>,
}

const CLIENTS: [Client; 9] = [
    Client {
        id: "claude-code",
        name: "Claude Code",
        extension: Some("anthropic.claude-code"),
        executable: Some("claude"),
        bundle: None,
    },
    Client {
        id: "claude-desktop",
        name: "Claude Desktop",
        extension: None,
        executable: None,
        bundle: Some("Claude"),
    },
    Client {
        id: "codex",
        name: "Codex",
        extension: Some("openai.chatgpt"),
        executable: Some("codex"),
        bundle: Some("Codex"),
    },
    Client {
        id: "cursor",
        name: "Cursor",
        extension: None,
        executable: Some("cursor"),
        bundle: Some("Cursor"),
    },
    Client {
        id: "windsurf",
        name: "Windsurf",
        extension: None,
        executable: Some("windsurf"),
        bundle: Some("Windsurf"),
    },
    Client {
        id: "devin",
        name: "Devin",
        extension: None,
        executable: None,
        bundle: Some("Devin"),
    },
    Client {
        id: "gemini",
        name: "Gemini CLI",
        extension: None,
        executable: Some("gemini"),
        bundle: None,
    },
    Client {
        id: "cline",
        name: "Cline",
        extension: Some("saoudrizwan.claude-dev"),
        executable: None,
        bundle: None,
    },
    Client {
        id: "roo-code",
        name: "Roo Code",
        extension: Some("rooveterinaryinc.roo-cline"),
        executable: None,
        bundle: None,
    },
];

fn metadata(client: &Client) -> Value {
    let codex = client.id == "codex";
    json!({
        "id": client.id,
        "name": client.name,
        "format": if codex { "toml" } else { "json" },
        "map": if codex { "mcp_servers" } else { "mcpServers" }
    })
}

pub fn target(request: &Value) -> Reply {
    let id = request_string(request, "id")?;
    Ok(CLIENTS
        .iter()
        .find(|client| client.id == id)
        .map_or(Value::Null, metadata))
}

fn path_parts<'a>(prefix: &[&'a str], suffix: &[&'a str]) -> Vec<&'a str> {
    prefix.iter().chain(suffix).copied().collect()
}

pub fn plans(request: &Value) -> Reply {
    let home = request_string(request, "home")?;
    let platform = request_string(request, "platform")?;
    let supplied = |name: &str| request[name].as_str().filter(|value| !value.is_empty());
    let xdg = supplied("xdg").map_or_else(|| vec![home, ".config"], |dir| vec![dir]);
    let root = match platform {
        "win32" => {
            supplied("appData").map_or_else(|| vec![home, "AppData", "Roaming"], |dir| vec![dir])
        }
        "darwin" => vec![home, "Library", "Application Support"],
        _ => xdg.clone(),
    };
    let xdg = if platform == "win32" { &root } else { &xdg };
    let storage = path_parts(&root, &["Code", "User", "globalStorage"]);
    let claude = supplied("claude");
    let codex_dir = supplied("codex");
    let codex = codex_dir.map_or_else(|| vec![home, ".codex"], |dir| vec![dir]);
    let mut plans = Vec::with_capacity(CLIENTS.len());
    for client in &CLIENTS {
        let (config_candidates, dir_signal) = match client.id {
            "claude-code" => (
                json!([[claude.unwrap_or(home), ".claude.json"]]),
                claude.map_or_else(|| json!([home, ".claude"]), |dir| json!(dir)),
            ),
            "claude-desktop" => (
                json!([path_parts(&root, &["Claude", "claude_desktop_config.json"])]),
                json!(path_parts(&root, &["Claude"])),
            ),
            "codex" => (
                json!([path_parts(&codex, &["config.toml"])]),
                codex_dir.map_or_else(|| json!(codex), |dir| json!(dir)),
            ),
            "cursor" => (
                json!([[home, ".cursor", "mcp.json"]]),
                json!([home, ".cursor"]),
            ),
            "windsurf" => (
                json!([[home, ".codeium", "windsurf", "mcp_config.json"]]),
                json!([home, ".codeium", "windsurf"]),
            ),
            "devin" => (
                json!([path_parts(xdg, &["devin", "mcp_config.json"])]),
                json!(path_parts(xdg, &["devin"])),
            ),
            "gemini" => (
                json!([[home, ".gemini", "settings.json"]]),
                json!([home, ".gemini"]),
            ),
            "cline" => {
                let config_candidates = supplied("cline").map_or_else(
                    || {
                        json!([
                            [
                                home,
                                ".cline",
                                "data",
                                "settings",
                                "cline_mcp_settings.json"
                            ],
                            path_parts(
                                &storage,
                                &[
                                    "saoudrizwan.claude-dev",
                                    "settings",
                                    "cline_mcp_settings.json"
                                ]
                            )
                        ])
                    },
                    |file| json!([file]),
                );
                (config_candidates, Value::Null)
            }
            "roo-code" => (
                json!([path_parts(
                    &storage,
                    &[
                        "rooveterinaryinc.roo-cline",
                        "settings",
                        "mcp_settings.json"
                    ]
                )]),
                Value::Null,
            ),
            _ => unreachable!("catalogued client"),
        };
        let app_dirs = match client.id {
            "claude-desktop" if platform != "darwin" => json!([
                [home, "Applications", "Claude.app"],
                path_parts(&root, &["Claude"])
            ]),
            "claude-desktop" | "cursor" | "windsurf" => {
                json!([[
                    home,
                    "Applications",
                    format!("{}.app", client.bundle.unwrap()).as_str()
                ]])
            }
            _ => json!([]),
        };
        let system_bundle = client
            .bundle
            .filter(|_| platform == "darwin" && request["systemInstallations"] == true)
            .map(|name| format!("/Applications/{name}.app"));
        let system_executables = match (platform, supplied("localAppData"), client.bundle) {
            ("win32", Some(dir), Some(bundle)) => {
                let executable = format!("{bundle}.exe");
                json!([
                    [dir, "Programs", bundle, executable.as_str()],
                    [dir, bundle, executable.as_str()]
                ])
            }
            _ => json!([]),
        };
        let mut plan = metadata(client);
        plan["configs"] = config_candidates;
        plan["dir"] = dir_signal;
        plan["appDirs"] = app_dirs;
        plan["systemBundle"] = json!(system_bundle);
        plan["systemExecutables"] = system_executables;
        plan["extensionId"] = json!(client.extension);
        plan["executable"] = json!(client.executable);
        plans.push(plan);
    }
    Ok(json!(plans))
}

pub fn detected(request: &Value) -> Reply {
    let id = request_string(request, "id")?;
    let client = CLIENTS
        .iter()
        .find(|client| client.id == id)
        .ok_or_else(|| format!("unknown client id: {id}"))?;
    let mut reasons = Vec::new();
    if request["filePresent"] == true {
        reasons.push("config file present".to_owned());
    } else if request["dirPresent"] == true {
        reasons.push("application directory present".to_owned());
    }
    if let Some(extension) = client
        .extension
        .filter(|_| request["extensionPresent"] == true)
    {
        reasons.push(format!("extension {extension} installed"));
    }
    if let Some(executable) = client
        .executable
        .filter(|_| request["pathExecutable"] == true)
    {
        reasons.push(format!("executable {executable} on PATH"));
    }
    for (fact, reason) in [
        ("appBundle", "application bundle present"),
        ("systemBundle", "installed application bundle"),
        ("systemExecutable", "installed application executable"),
    ] {
        if request[fact] == true {
            reasons.push(reason.to_owned());
        }
    }
    let mut result = metadata(client);
    result.as_object_mut().unwrap().remove("map");
    result["configPath"] = json!(request_string(request, "configPath")?);
    result["detected"] = json!(!reasons.is_empty());
    result["reason"] = json!(if reasons.is_empty() {
        "not detected".to_owned()
    } else {
        reasons.join("; ")
    });
    Ok(result)
}

pub fn owned(request: &Value) -> Reply {
    let same_command =
        request["command"].is_string() && request["command"] == request["expectedCommand"];
    let same_args = request["args"].is_string() && request["args"] == request["expectedArgs"];
    Ok(json!(same_command && same_args))
}

enum RegistrationState {
    Absent,
    Enabled,
    Disabled,
    Conflict,
}

impl RegistrationState {
    fn parse(value: &Value) -> Result<Self, String> {
        match value.as_str() {
            Some("absent") => Ok(Self::Absent),
            Some("enabled") => Ok(Self::Enabled),
            Some("disabled") => Ok(Self::Disabled),
            Some("conflict") => Ok(Self::Conflict),
            _ => Err("invalid client registration state".to_owned()),
        }
    }
}

pub fn registration_plan(request: &Value) -> Reply {
    use RegistrationState::*;

    let enabled = request["enabled"]
        .as_bool()
        .ok_or_else(|| "missing client registration intent".to_owned())?;
    let current = RegistrationState::parse(&request["status"])?;
    let previous = request
        .get("previousStatus")
        .filter(|status| !status.is_null())
        .map(RegistrationState::parse)
        .transpose()?;
    let edit = |action| json!({"action":action});
    let done = |status, message| json!({"result":{"status":status,"message":message}});
    Ok(match (enabled, current, previous) {
        (true, Conflict, Some(Enabled | Disabled)) => edit("replace"),
        (_, Conflict, _) => done(
            "conflict",
            "refusing to overwrite the foreign entry named \"agentdesklink\"",
        ),
        (false, Absent, _) => done(
            "disabled",
            "nothing to remove: no AgentDeskLink entry is configured",
        ),
        (false, _, _) => edit("remove"),
        (true, Enabled, _) => done("enabled", "AgentDeskLink MCP entry is already configured"),
        (true, Absent, _) => edit("insert"),
        (true, Disabled, _) => edit("enable"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_registration_plan_only_replaces_a_verified_previous_registration() {
        for previous_status in [None, Some("absent"), Some("conflict")] {
            let request =
                json!({"status":"conflict","enabled":true,"previousStatus":previous_status});
            assert_eq!(
                registration_plan(&request).unwrap()["result"]["status"],
                "conflict"
            );
        }
        for previous_status in ["enabled", "disabled"] {
            let request =
                json!({"status":"conflict","enabled":true,"previousStatus":previous_status});
            assert_eq!(registration_plan(&request).unwrap()["action"], "replace");
            let request =
                json!({"status":"conflict","enabled":false,"previousStatus":previous_status});
            assert_eq!(
                registration_plan(&request).unwrap()["result"]["status"],
                "conflict"
            );
        }
    }
}
