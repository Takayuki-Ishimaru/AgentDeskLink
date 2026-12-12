//! The extension core as ordinary Rust functions and types.
//!
//! Every operation can be reached through `dispatch(number, json)` (the entry the retired
//! WebAssembly host used). The sidecar calls the same code through this module: either one
//! function per operation, or `call` with an `Operation` for JSON-shaped requests.
//! Behaviour is identical because every function ends in the same implementation.

use crate::{
    Reply, approval, approval_ticket, clients, config_io, launch, manifest, permission_projection,
    update, workspace_config,
};
use serde_json::{Value, json};

/// The operation numbers of `dispatch`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Operation {
    Host = 0,
    Manifest = 1,
    LaunchReadiness = 2,
    LaunchCurrent = 3,
    LaunchConflict = 4,
    LaunchFingerprint = 5,
    FindUpdate = 6,
    UpdateUrl = 7,
    RolloutBucket = 8,
    IsNewer = 9,
    ApprovalParse = 10,
    ApprovalVisibleText = 11,
    ClientPlans = 12,
    ClientDetected = 13,
    ClientTarget = 14,
    ClientOwned = 15,
    ConfigRead = 16,
    ConfigWrite = 17,
    PanelCommand = 18,
    PanelProject = 19,
    PanelDesktopWriteOrder = 20,
    WorkspaceSettings = 21,
    WorkspaceProfiles = 22,
    PanelMarkup = 23,
    ApprovalTicket = 24,
    ApprovalGrants = 25,
    PanelPermission = 26,
    ClientRegistrationPlan = 27,
    PermissionProjection = 28,
}

impl Operation {
    pub fn code(self) -> u32 {
        self as u32
    }

    pub fn from_code(code: u32) -> Option<Self> {
        use Operation::*;
        const ALL: [Operation; 29] = [
            Host,
            Manifest,
            LaunchReadiness,
            LaunchCurrent,
            LaunchConflict,
            LaunchFingerprint,
            FindUpdate,
            UpdateUrl,
            RolloutBucket,
            IsNewer,
            ApprovalParse,
            ApprovalVisibleText,
            ClientPlans,
            ClientDetected,
            ClientTarget,
            ClientOwned,
            ConfigRead,
            ConfigWrite,
            PanelCommand,
            PanelProject,
            PanelDesktopWriteOrder,
            WorkspaceSettings,
            WorkspaceProfiles,
            PanelMarkup,
            ApprovalTicket,
            ApprovalGrants,
            PanelPermission,
            ClientRegistrationPlan,
            PermissionProjection,
        ];
        ALL.get(code as usize).copied()
    }
}

/// Run one operation with a JSON request, exactly as `dispatch` does, without the byte framing.
///
/// `WorkspaceSettings`, `WorkspaceProfiles`, `ConfigRead` and `ConfigWrite` need a host
/// callback, which `dispatch` no longer has; here they use the closure functions of this module
/// (`read_workspace_settings`, `workspace_profiles`, `config_transaction`) and `call`
/// refuses them. `ApprovalGrants` uses the per-thread ledger; use `GrantLedgers` instead.
pub fn call(operation: Operation, request: &Value) -> Reply {
    match operation {
        Operation::WorkspaceSettings
        | Operation::WorkspaceProfiles
        | Operation::ConfigRead
        | Operation::ConfigWrite => Err("this operation needs host callbacks; call its typed function".to_owned()),
        other => crate::dispatch_call(other.code(), request),
    }
}

// ---------------------------------------------------------------- runtime manifest

/// The bundled runtime target for a host, e.g. `win32-x64`.
pub fn host_target(platform: &str, arch: &str) -> Result<String, String> {
    manifest::host(&json!({ "platform": platform, "arch": arch })).map(|value| value.as_str().unwrap_or_default().to_owned())
}

/// The three targets a universal bundle carries.
pub use manifest::UNIVERSAL_TARGETS;

/// A schema-4 component manifest (`runtime/manifest.json` of one target).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NativeManifest {
    pub target: String,
    pub executable: String,
    pub sha256: String,
    pub helper: Option<HelperManifest>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HelperManifest {
    pub executable: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ManifestSelection {
    /// A component manifest that passed every check.
    Native(NativeManifest),
    /// A universal index: the component lives in this child directory.
    Child(String),
}

pub const ONLY_NATIVE_RUNTIME: &str = "このバージョンはネイティブランタイムのみに対応します / only the native runtime (manifest schemaVersion 4) is supported";

/// Validate a manifest for `target` on `platform`. `child` is true for the manifest inside a
/// universal bundle's child directory. Manifests of the retired runtime (schema 2) are refused.
pub fn parse_manifest(text: &str, target: &str, platform: &str, child: bool) -> Result<ManifestSelection, String> {
    let reply = manifest::parse(&json!({ "text": text, "target": target, "platform": platform, "child": child }))?;
    if let Some(name) = reply["child"].as_str() {
        return Ok(ManifestSelection::Child(name.to_owned()));
    }
    let raw = &reply["manifest"];
    if raw["schemaVersion"] != 4 {
        return Err(ONLY_NATIVE_RUNTIME.to_owned());
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Ok(ManifestSelection::Native(NativeManifest {
        target: text(&raw["target"]),
        executable: text(&raw["executable"]),
        sha256: text(&raw["sha256"]),
        helper: raw["helper"].is_object().then(|| HelperManifest {
            executable: text(&raw["helper"]["executable"]),
            sha256: text(&raw["helper"]["sha256"]),
        }),
    }))
}

// ---------------------------------------------------------------- updates

pub const GITHUB_RELEASES_URL: &str = "https://api.github.com/repos/Takayuki-Ishimaru/AgentDeskLink/releases?per_page=100";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubUpdate {
    pub version: String,
    pub url: String,
    pub sha256: String,
}

/// Pick the newest published release for this host. `rollout_id` is the installation id for
/// an automatic check (staged rollout applies); `None` is a manual check. `native` selects
/// the `-native.vsix` host component assets.
pub fn find_update(
    releases: &Value,
    platform: &str,
    arch: &str,
    rollout_id: Option<&str>,
    native: bool,
) -> Result<Option<GitHubUpdate>, String> {
    let reply = update::find(&json!({
        "releases": releases,
        "platform": platform,
        "arch": arch,
        "rolloutId": rollout_id,
        "native": native,
    }))?;
    if reply.is_null() {
        return Ok(None);
    }
    let text = |key: &str| reply[key].as_str().unwrap_or_default().to_owned();
    Ok(Some(GitHubUpdate {
        version: text("version"),
        url: text("url"),
        sha256: text("sha256"),
    }))
}

/// The staged-rollout bucket 0..=99 of an installation for a release version.
pub fn rollout_bucket(id: &str, version: &str) -> u32 {
    update::bucket(&json!({ "id": id, "version": version }))
        .ok()
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as u32
}

/// SemVer "latest is newer than current" with the historical Node comparison rules.
pub fn is_newer_update(latest: &str, current: &str) -> Result<bool, String> {
    update::is_newer(&json!({ "latest": latest, "current": current })).map(|value| value == true)
}

/// Whether a URL may be requested or followed while updating: the fixed GitHub repository's
/// releases API and asset URLs, and GitHub's release-asset CDN, over https without
/// credentials, port or fragment. The URL is normalized as the WHATWG parser does for the
/// parts that matter here (scheme and host case, default port, dot segments, backslashes).
pub fn is_github_update_url(raw: &str) -> bool {
    let Some(parts) = UrlParts::parse(raw) else {
        return false;
    };
    update::allows_url(&json!({
        "secure": parts.secure,
        "host": parts.host,
        "path": parts.path,
        "query": parts.query,
    }))
    .is_ok_and(|value| value == true)
}

struct UrlParts {
    secure: bool,
    host: String,
    path: String,
    query: String,
}

impl UrlParts {
    fn parse(raw: &str) -> Option<Self> {
        let cleaned: String = raw
            .trim_matches(|c: char| c <= ' ')
            .chars()
            .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
            .collect();
        let (scheme, rest) = cleaned.split_once(':')?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
            return None;
        }
        let rest = rest.replace('\\', "/");
        let rest = rest.trim_start_matches('/');
        let (before_hash, hash) = match rest.split_once('#') {
            Some((before, hash)) => (before, hash),
            None => (rest, ""),
        };
        let (before_query, query) = match before_hash.split_once('?') {
            Some((before, query)) => (before, format!("?{query}")),
            None => (before_hash, String::new()),
        };
        let (authority, path) = match before_query.find('/') {
            Some(index) => (&before_query[..index], &before_query[index..]),
            None => (before_query, "/"),
        };
        if authority.is_empty() {
            return None;
        }
        let credentials = authority.contains('@');
        let host_port = authority.rsplit('@').next().unwrap_or_default();
        let (host, port) = match host_port.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(']') || host.contains(']') => (host, port),
            _ => (host_port, ""),
        };
        let port_given = !port.is_empty() && port != "443";
        let host = host.to_ascii_lowercase();
        let shown_host = if port_given { format!("{host}:{port}") } else { host };
        Some(Self {
            secure: scheme == "https" && !credentials && hash.is_empty() && !port_given,
            host: shown_host,
            path: normalize_path(path),
            query: if query == "?" { String::new() } else { query },
        })
    }
}

fn normalize_path(path: &str) -> String {
    let mut segments: Vec<String> = Vec::new();
    for segment in path.split('/').skip(1) {
        let lower = segment.to_ascii_lowercase();
        match lower.as_str() {
            "." | "%2e" => {}
            ".." | ".%2e" | "%2e." | "%2e%2e" => {
                segments.pop();
            }
            _ => segments.push(segment.to_owned()),
        }
    }
    let last_is_dot = path
        .rsplit('/')
        .next()
        .is_some_and(|last| matches!(last.to_ascii_lowercase().as_str(), "." | ".." | "%2e" | ".%2e" | "%2e." | "%2e%2e"));
    let mut out = format!("/{}", segments.join("/"));
    if last_is_dot && !out.ends_with('/') {
        out.push('/');
    }
    out
}

// ---------------------------------------------------------------- launch decisions

pub fn launch_readiness(request: &Value) -> Reply {
    launch::readiness(request)
}
pub fn launch_current(request: &Value) -> Reply {
    launch::current(request)
}
pub fn launch_conflict(request: &Value) -> Reply {
    launch::conflict(request)
}
pub fn launch_fingerprint(request: &Value) -> Reply {
    launch::fingerprint(request)
}

// ---------------------------------------------------------------- approvals

pub fn parse_approval(request: &Value) -> Reply {
    approval::parse(request)
}
pub fn approval_visible_text(request: &Value) -> Reply {
    approval::visible_text(request)
}
/// One transition of an approval ticket (operation 24).
pub fn approval_ticket_step(request: &Value) -> Reply {
    approval_ticket::step(request)
}
pub use crate::approval_grant::GrantLedgers;

// ---------------------------------------------------------------- clients

pub use crate::clients::{
    detected as client_detected, owned as client_owned, plans as client_plans,
    registration_plan as client_registration_plan, target as client_target,
};

/// Ownership of a registration entry: the JSON texts of command and args must be identical.
pub fn client_entry_owned(command: &str, args: &[String], expected_command: &str, expected_args: &[String]) -> bool {
    clients::owned(&json!({
        "command": json!(command).to_string(),
        "args": json!(args).to_string(),
        "expectedCommand": json!(expected_command).to_string(),
        "expectedArgs": json!(expected_args).to_string(),
    }))
    .is_ok_and(|value| value == true)
}

// ---------------------------------------------------------------- permissions

/// Project the permission settings (operation 28).
pub fn project_permissions(request: &Value) -> Reply {
    permission_projection::run(request)
}

// ---------------------------------------------------------------- workspace settings

pub use workspace_config::{DefaultValue as WorkspaceDefault, Effect as WorkspaceEffect, Key as WorkspaceKey};

/// Read every VS Code setting the extension uses through `effect` (operation 21).
/// `Inspect` returns two bits per scope (folder, workspace, global); the other effects are
/// applied by the closure and their return values are ignored.
pub fn read_workspace_settings(legacy: bool, effect: impl FnMut(WorkspaceEffect, WorkspaceKey, u32) -> u32) {
    workspace_config::read_with(legacy, effect);
}

/// The default-value profiles to write (operation 22). `present(key)` tells whether a
/// historical setting is stored; it stops being called after the first `true`.
pub fn workspace_profiles(request: &Value, present: impl FnMut(WorkspaceKey) -> bool) -> Reply {
    workspace_config::profiles_with(request, present)
}

// ---------------------------------------------------------------- config transaction

pub use config_io::Operation as ConfigStep;
pub use config_io::{BACKUP, EXISTS, INVALID_UTF8, LOCK, MISSING, NOT_REGULAR, SYMLINK, TARGET, TEMP, TOO_LARGE};

/// The config read (`write == false`) or write transaction over host file primitives
/// (operations 16 and 17). Native hosts normally use `read_config_file` and
/// `write_config_file` instead; this keeps the transaction testable with a fake primitive.
pub fn config_transaction(write: bool, request: &Value, primitive: impl FnMut(ConfigStep, i32) -> i32) -> Reply {
    config_io::run_with(write, request, primitive)
}
