//! Detect AI clients and edit their MCP server registrations (port of `ai-clients.ts`).
//!
//! The parsing and editing live in the other modules of this crate; this file is the
//! transaction around them: read the snapshot, decide, edit the bytes and hand them to a
//! compare-and-swap writer. The writer is a trait so a host can add its own failure
//! handling and tests can observe or interleave the file operations.

use crate::{clients, config_native, edit_config};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

pub const AGENT_NAME: &str = "agentdesklink";
pub const MAX_CONFIG_BYTES: usize = 16 * 1024 * 1024;
const BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

/// The 9 supported clients, in report order.
pub const CLIENT_IDS: [&str; 9] = [
    "claude-code",
    "claude-desktop",
    "codex",
    "cursor",
    "windsurf",
    "devin",
    "gemini",
    "cline",
    "roo-code",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientInfo {
    pub id: String,
    pub name: String,
    pub config_path: PathBuf,
    /// `"json"` or `"toml"`.
    pub format: String,
    pub detected: bool,
    pub reason: String,
}

/// Inputs that decide where clients live. Nothing falls back to the real machine.
#[derive(Clone, Debug, Default)]
pub struct DetectOptions {
    pub home: String,
    /// `"darwin"`, `"win32"` or `"linux"`.
    pub platform: String,
    pub env: HashMap<String, String>,
    pub extension_ids: Vec<String>,
    /// Look at `/Applications` and `%LOCALAPPDATA%\Programs` (true for the real machine).
    pub system_installations: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Registration {
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Enabled,
    Disabled,
    Conflict,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientResult {
    pub id: String,
    pub name: String,
    pub config_path: PathBuf,
    pub status: Status,
    pub message: String,
}

/// What the writer must publish: `updated` replaces `snapshot` only if the file still holds
/// exactly `snapshot` (`None` means the file must be absent).
pub struct ConfigEdit<'a> {
    pub snapshot: Option<&'a [u8]>,
    pub updated: &'a [u8],
    pub mode: u32,
    pub backup: bool,
}

pub trait ConfigFiles {
    fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String>;
    fn write(&self, path: &Path, edit: &ConfigEdit) -> Result<(), String>;
}

/// The real files, through the symlink-refusing, lock-taking writer of `config_native`.
pub struct HostConfigFiles;

impl ConfigFiles for HostConfigFiles {
    fn read(&self, path: &Path) -> Result<(Option<Vec<u8>>, u32), String> {
        match config_native::read_config_file(path) {
            Ok(Some((bytes, mode))) => Ok((Some(bytes), mode)),
            Ok(None) => Ok((None, 0o600)),
            Err(error) => Err(error.to_owned()),
        }
    }

    fn write(&self, path: &Path, edit: &ConfigEdit) -> Result<(), String> {
        config_native::write_config_file(
            path,
            edit.snapshot,
            edit.updated,
            edit.mode,
            edit.backup,
            std::process::id(),
        )
        .map_err(str::to_owned)
    }
}

fn candidate(value: &Value) -> PathBuf {
    match value {
        Value::Array(parts) => parts.iter().filter_map(Value::as_str).collect(),
        other => PathBuf::from(other.as_str().unwrap_or_default()),
    }
}

fn is_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

fn is_directory(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn path_executable(options: &DetectOptions, name: &str) -> bool {
    let Some(path) = options.env.get("PATH").filter(|path| !path.is_empty()) else {
        return false;
    };
    let windows = options.platform == "win32";
    let extensions: Vec<String> = if windows {
        options
            .env
            .get("PATHEXT")
            .filter(|value| !value.is_empty())
            .map_or(".exe;.cmd;.bat", String::as_str)
            .split(';')
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    let delimiter = if windows || cfg!(windows) { ';' } else { ':' };
    path.split(delimiter)
        .filter(|dir| !dir.is_empty() && Path::new(dir).is_absolute())
        .any(|dir| {
            extensions
                .iter()
                .any(|ext| is_file(&Path::new(dir).join(format!("{name}{ext}"))))
        })
}

/// Look at the machine and report every supported client.
pub fn detect_clients(options: &DetectOptions) -> Vec<ClientInfo> {
    let env = |key: &str| options.env.get(key).map(String::as_str);
    let plans = clients::plans(&json!({
        "home": options.home,
        "platform": options.platform,
        "systemInstallations": options.system_installations,
        "appData": env("APPDATA"),
        "localAppData": env("LOCALAPPDATA"),
        "xdg": env("XDG_CONFIG_HOME"),
        "claude": env("CLAUDE_CONFIG_DIR"),
        "codex": env("CODEX_HOME"),
        "cline": env("CLINE_MCP_SETTINGS_PATH"),
    }))
    .expect("client plans take only strings");
    let installed: Vec<String> = options
        .extension_ids
        .iter()
        .map(|id| id.to_lowercase())
        .collect();
    plans
        .as_array()
        .into_iter()
        .flatten()
        .map(|plan| {
            let configs: Vec<PathBuf> = plan["configs"]
                .as_array()
                .into_iter()
                .flatten()
                .map(candidate)
                .collect();
            let existing = configs.iter().find(|path| is_file(path));
            let any = |key: &str, test: fn(&Path) -> bool| {
                plan[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|value| test(&candidate(value)))
            };
            let detected = clients::detected(&json!({
                "id": plan["id"],
                "configPath": existing.or(configs.first()).map(|path| path.to_string_lossy().into_owned()),
                "filePresent": existing.is_some(),
                "dirPresent": existing.is_none() && !plan["dir"].is_null() && is_directory(&candidate(&plan["dir"])),
                "extensionPresent": plan["extensionId"].as_str().is_some_and(|id| installed.iter().any(|known| known == id)),
                "pathExecutable": plan["executable"].as_str().is_some_and(|name| path_executable(options, name)),
                "appBundle": any("appDirs", is_directory),
                "systemBundle": plan["systemBundle"].as_str().is_some_and(|dir| is_directory(Path::new(dir))),
                "systemExecutable": any("systemExecutables", is_file),
            }))
            .expect("detected facts are well formed");
            ClientInfo {
                id: detected["id"].as_str().unwrap_or_default().to_owned(),
                name: detected["name"].as_str().unwrap_or_default().to_owned(),
                config_path: PathBuf::from(detected["configPath"].as_str().unwrap_or_default()),
                format: detected["format"].as_str().unwrap_or_default().to_owned(),
                detected: detected["detected"] == true,
                reason: detected["reason"].as_str().unwrap_or_default().to_owned(),
            }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    Absent,
    Enabled,
    Disabled,
    Conflict,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Conflict => "conflict",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "absent" => Self::Absent,
            "enabled" => Self::Enabled,
            "disabled" => Self::Disabled,
            "conflict" => Self::Conflict,
            _ => return None,
        })
    }
}

struct Target {
    id: String,
    name: String,
    toml: bool,
    map: String,
}

struct Loaded {
    state: State,
    snapshot: Option<Vec<u8>>,
    mode: u32,
    bom: bool,
}

fn target_of(id: &str) -> Result<Target, String> {
    let value = clients::target(&json!({ "id": id }))?;
    if value.is_null() {
        return Err(format!("unknown client id: {id}"));
    }
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    Ok(Target {
        id: text("id"),
        name: text("name"),
        toml: value["format"] == "toml",
        map: text("map"),
    })
}

fn json_request(target: &Target, registration: &Registration) -> Value {
    json!({
        "map": target.map,
        "name": AGENT_NAME,
        "registration": json!({ "command": registration.command, "args": registration.args }).to_string(),
    })
}

/// The registration state of the managed entry in `contents` (BOM already removed).
fn registration_state(
    target: &Target,
    contents: &[u8],
    registration: &Registration,
) -> Result<State, String> {
    let cannot = || "cannot inspect the config".to_owned();
    if !target.toml {
        let request = json_request(target, registration).to_string();
        let reply = edit_config(3, contents, request.as_bytes()).ok_or_else(cannot)?;
        let reply: Value = serde_json::from_slice(&reply).map_err(|error| error.to_string())?;
        if let Some(error) = reply["error"].as_str() {
            return Err(error.to_owned());
        }
        return reply["status"]
            .as_str()
            .and_then(State::parse)
            .ok_or_else(cannot);
    }
    let request = json!({ "map": target.map, "name": AGENT_NAME }).to_string();
    let reply = edit_config(2, contents, request.as_bytes()).ok_or_else(cannot)?;
    let reply: Value = serde_json::from_slice(&reply).map_err(|error| error.to_string())?;
    if let Some(error) = reply["error"].as_str() {
        return Err(error.to_owned());
    }
    let Some(entry) = reply.get("entry") else {
        return Ok(State::Absent);
    };
    let args: Option<Vec<&str>> = entry["args"]
        .as_array()
        .and_then(|args| args.iter().map(Value::as_str).collect());
    let same = entry["command"].as_str() == Some(registration.command.as_str())
        && args.is_some_and(|args| {
            args.len() == registration.args.len()
                && args.iter().zip(&registration.args).all(|(a, b)| a == b)
        });
    if !same {
        return Ok(State::Conflict);
    }
    Ok(if entry["disabled"] == true || entry["enabled"] == false {
        State::Disabled
    } else {
        State::Enabled
    })
}

fn validate(registration: &Registration) -> Result<(), String> {
    if registration.command.is_empty() {
        return Err("registration.command must be a non-empty string".to_owned());
    }
    Ok(())
}

fn load(
    target: &Target,
    path: &Path,
    registration: &Registration,
    files: &dyn ConfigFiles,
) -> Result<Loaded, String> {
    let (snapshot, mode) = files.read(path)?;
    let Some(bytes) = snapshot else {
        return Ok(Loaded {
            state: State::Absent,
            snapshot: None,
            mode,
            bom: false,
        });
    };
    let bom = bytes.starts_with(&BOM);
    let state = registration_state(target, &bytes[if bom { BOM.len() } else { 0 }..], registration)?;
    Ok(Loaded {
        state,
        snapshot: Some(bytes),
        mode,
        bom,
    })
}

fn contents(loaded: &Loaded) -> &[u8] {
    loaded
        .snapshot
        .as_deref()
        .map_or(&[][..], |bytes| &bytes[if loaded.bom { BOM.len() } else { 0 }..])
}

fn result(target: &Target, path: &Path, status: Status, message: impl Into<String>) -> ClientResult {
    ClientResult {
        id: target.id.clone(),
        name: target.name.clone(),
        config_path: path.to_owned(),
        status,
        message: message.into(),
    }
}

/// Report whether `client` has the managed entry, without changing anything.
pub fn inspect_client(
    client: &ClientInfo,
    registration: &Registration,
    files: &dyn ConfigFiles,
) -> Result<ClientResult, String> {
    let target = target_of(&client.id)?;
    validate(registration)?;
    let path = &client.config_path;
    let loaded = match load(&target, path, registration, files) {
        Ok(loaded) => loaded,
        Err(message) => return Ok(result(&target, path, Status::Error, message)),
    };
    Ok(match loaded.state {
        State::Absent => result(&target, path, Status::Disabled, "AgentDeskLink MCP entry is not configured"),
        State::Conflict => result(
            &target,
            path,
            Status::Conflict,
            format!("an entry named \"{AGENT_NAME}\" already exists with a different command or args"),
        ),
        State::Enabled => result(&target, path, Status::Enabled, "AgentDeskLink managed registration"),
        State::Disabled => result(&target, path, Status::Disabled, "AgentDeskLink managed registration"),
    })
}

/// Add, enable, replace (when `previous` is the registration being replaced) or remove the managed entry.
pub fn configure_client(
    client: &ClientInfo,
    registration: &Registration,
    enabled: bool,
    previous: Option<&Registration>,
    files: &dyn ConfigFiles,
) -> Result<ClientResult, String> {
    let target = target_of(&client.id)?;
    validate(registration)?;
    let path = &client.config_path;
    let loaded = match load(&target, path, registration, files) {
        Ok(loaded) => loaded,
        Err(message) => return Ok(result(&target, path, Status::Error, message)),
    };
    let source = contents(&loaded);
    let mut previous_state = None;
    if enabled
        && loaded.state == State::Conflict
        && let Some(previous) = previous.filter(|previous| validate(previous).is_ok())
    {
        match registration_state(&target, source, previous) {
            Ok(state) => previous_state = Some(state),
            Err(message) => return Ok(result(&target, path, Status::Error, message)),
        }
    }
    let plan = clients::registration_plan(&json!({
        "enabled": enabled,
        "status": loaded.state.name(),
        "previousStatus": previous_state.map(State::name),
    }))?;
    if let Some(done) = plan.get("result") {
        let status = match done["status"].as_str() {
            Some("enabled") => Status::Enabled,
            Some("disabled") => Status::Disabled,
            _ => Status::Conflict,
        };
        return Ok(result(&target, path, status, done["message"].as_str().unwrap_or_default()));
    }
    let action = plan["action"].as_str().unwrap_or_default();
    let replacing = (action == "replace").then_some(previous).flatten();
    let request = if target.toml {
        let mut request = json!({ "map": target.map, "name": AGENT_NAME, "action": action });
        if action == "insert" || action == "replace" {
            request["command"] = json!(registration.command);
            request["args"] = json!(registration.args);
        }
        request
    } else {
        let mut request = json_request(&target, replacing.unwrap_or(registration));
        request["action"] = json!(action);
        if replacing.is_some() {
            request["replacement"] = json_request(&target, registration)["registration"].clone();
        }
        request
    };
    let Some(edited) = edit_config(u32::from(target.toml), source, request.to_string().as_bytes())
    else {
        return Ok(result(&target, path, Status::Error, "cannot build the updated config"));
    };
    let updated = if loaded.bom && loaded.snapshot.is_some() {
        [&BOM[..], &edited].concat()
    } else {
        edited
    };
    if updated.len() > MAX_CONFIG_BYTES {
        return Ok(result(&target, path, Status::Error, "updated config would exceed 16 MiB"));
    }
    let status = if enabled { Status::Enabled } else { Status::Disabled };
    if loaded.snapshot.as_deref() == Some(updated.as_slice()) {
        return Ok(result(&target, path, status, "config already in the requested state"));
    }
    let edit = ConfigEdit {
        snapshot: loaded.snapshot.as_deref(),
        updated: &updated,
        mode: loaded.mode,
        backup: target.toml,
    };
    if let Err(message) = files.write(path, &edit) {
        return Ok(result(&target, path, Status::Error, message));
    }
    let shown = path.display();
    Ok(result(
        &target,
        path,
        status,
        if enabled {
            format!("enabled AgentDeskLink MCP entry in {shown}")
        } else {
            format!("removed AgentDeskLink MCP entry from {shown}")
        },
    ))
}
