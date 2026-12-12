//! P3. Settings of the extension, derived from the host snapshot.
//!
//! Replaces `shared.ts` (`readSettings`, the default-value profiles) and
//! `permission-settings.ts` / `permissions.ts` (normalisation, the 65,536-byte
//! limit, the runtime configuration JSON). Label normalisation calls
//! `adl_engine_core` directly; the profile rules stay in
//! `adl_extension_core::workspace_config` (`read_with`, `profiles_with`).
//!
//! What the other modules use:
//!
//! * [`current`]: the [`Settings`] of the snapshot the sidecar holds, cached in
//!   [`State`] and refreshed by [`host_changed`] before any other hook runs.
//! * [`resolve_permissions`], [`mcp_permissions`], [`permission_error`],
//!   [`panel_permissions`]: the grants as the server receives them and as the
//!   panel shows them.
//! * [`runtime_settings_env_json`] produces `ADL_MCP_RUNTIME_SETTINGS`.
//!
//! A setting keeps the JSON value VS Code holds, because a hand-edited
//! `settings.json` can contain any type and the strict normalisation has to
//! see it to deny every grant.

use super::{
    host::{Context, HostChange, Snapshot, StateScope},
    runtime::platform as target_platform,
};
use adl_extension_core::{WorkspaceEffect, WorkspaceKey};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::{path::Path, sync::Arc};
use url::Url;

pub use adl_extension_core::WorkspaceKey as Key;

/// The memento that records which default-value profile applies.
pub const DEFAULTS_STATE: &str = "agentdesklink.permissionDefaults.v011";

/// Setting names (without the `agentdesklink.` prefix) in the numbering of
/// `WorkspaceKey`.
pub const KEY_NAMES: [&str; 23] = [
    "enabled",
    "syncClients",
    "autoUpdate",
    "checkForUpdates",
    "sessionIdleMinutes",
    "browserHeadless",
    "browserProxyServer",
    "browserProxyConnectByHostname",
    "operationMode",
    "browserOrigins",
    "browserResourceOrigins",
    "allowPersonalData",
    "desktopAppId",
    "desktopAppPath",
    "allowAllOperations",
    "allowPhysicalInput",
    "allowUnredactedImages",
    "allowLoopback",
    "allowPrivateNetwork",
    "allowAllBrowserOrigins",
    "allowAllApplications",
    "consequentialAllowLabels",
    "consequentialDenyLabels",
];

/// The settings that become grants, in the order the old host serialised them.
const GRANT_KEYS: [Key; 15] = [
    Key::BrowserOrigins,
    Key::BrowserResourceOrigins,
    Key::AllowPersonalData,
    Key::DesktopAppId,
    Key::DesktopAppPath,
    Key::AllowAllOperations,
    Key::OperationMode,
    Key::AllowPhysicalInput,
    Key::AllowUnredactedImages,
    Key::AllowLoopback,
    Key::AllowPrivateNetwork,
    Key::AllowAllBrowserOrigins,
    Key::AllowAllApplications,
    Key::ConsequentialAllowLabels,
    Key::ConsequentialDenyLabels,
];

const MAX_ORIGINS: usize = 64;
const MAX_LABELS: usize = 64;
const MAX_LABEL_LENGTH: usize = 64;
const MAX_ORIGIN_LENGTH: usize = 2048;
/// Limit of `ADL_MCP_PERMISSIONS`, the same as the server's `CONFIG_BYTES`.
pub const MAX_GRANT_BYTES: usize = 65_536;

pub fn key_name(key: Key) -> &'static str {
    KEY_NAMES[key.code() as usize]
}

/// Every setting the extension reads, with VS Code's scope precedence and the
/// default-value profile applied (`readSettings`).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    values: Vec<Value>,
}

impl Default for Settings {
    /// What an empty configuration reads as with the legacy profile: MCP off
    /// and every grant denied.
    fn default() -> Self {
        read(&Snapshot::default(), true)
    }
}

impl Settings {
    /// The value as stored, whatever its type.
    pub fn raw(&self, key: Key) -> &Value {
        &self.values[key.code() as usize]
    }

    /// True only for the JSON value `true`.
    pub fn flag(&self, key: Key) -> bool {
        *self.raw(key) == Value::Bool(true)
    }

    /// The string value, or `""` for any other type.
    pub fn text(&self, key: Key) -> &str {
        self.raw(key).as_str().unwrap_or_default()
    }

    pub fn enabled(&self) -> bool {
        self.flag(Key::Enabled)
    }
    pub fn sync_clients(&self) -> bool {
        self.flag(Key::SyncClients)
    }
    pub fn auto_update(&self) -> bool {
        self.flag(Key::AutoUpdate)
    }
    pub fn check_for_updates(&self) -> bool {
        self.flag(Key::CheckForUpdates)
    }
    pub fn operation_mode(&self) -> &str {
        self.text(Key::OperationMode)
    }
    pub fn allow_all_operations(&self) -> bool {
        self.flag(Key::AllowAllOperations)
    }
    pub fn allow_all_applications(&self) -> bool {
        self.flag(Key::AllowAllApplications)
    }
    pub fn desktop_app_id(&self) -> &str {
        self.text(Key::DesktopAppId)
    }
    pub fn desktop_app_path(&self) -> &str {
        self.text(Key::DesktopAppPath)
    }

    /// All settings as one object.
    #[cfg(test)]
    pub fn to_json(&self) -> Value {
        Value::Object(
            KEY_NAMES
                .iter()
                .zip(&self.values)
                .map(|(name, value)| ((*name).to_owned(), value.clone()))
                .collect(),
        )
    }

    /// Only the grants: connection and update settings never become
    /// permissions (`grantInput`).
    pub fn grant_input(&self) -> Value {
        Value::Object(
            GRANT_KEYS
                .iter()
                .map(|key| (key_name(*key).to_owned(), self.raw(*key).clone()))
                .collect(),
        )
    }

    #[cfg(test)]
    pub fn with(mut self, key: Key, value: Value) -> Self {
        self.values[key.code() as usize] = value;
        self
    }
}

fn default_value(selector: u32) -> Value {
    // The numbering of `WorkspaceDefault`.
    match selector {
        0 => json!(false),
        1 => json!(true),
        2 => json!("standard"),
        3 => json!("read_only"),
        4 => json!(15),
        5 => json!(""),
        _ => json!([]),
    }
}

fn setting_code(value: Option<&Value>) -> u32 {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(true)) => 2,
        Some(Value::String(text)) if text == "ask" => 3,
        Some(_) => 1,
    }
}

/// Reads the settings from a snapshot. `legacy` selects the default-value
/// profile for permissions that are not set explicitly.
pub fn read(snapshot: &Snapshot, legacy: bool) -> Settings {
    let mut values = vec![Value::Null; KEY_NAMES.len()];
    adl_extension_core::read_workspace_settings(legacy, |effect, key, selector| {
        let index = key.code() as usize;
        let entry = snapshot.config.get(KEY_NAMES[index]);
        // Workspace folder, workspace, global: VS Code's precedence.
        let scopes = entry.map(|entry| [&entry.folder, &entry.workspace, &entry.global]);
        match effect {
            WorkspaceEffect::Inspect => scopes.map_or(0, |scopes| {
                setting_code(scopes[0].as_ref())
                    | (setting_code(scopes[1].as_ref()) << 2)
                    | (setting_code(scopes[2].as_ref()) << 4)
            }),
            WorkspaceEffect::Select => {
                values[index] = scopes
                    .and_then(|scopes| scopes.get(selector as usize).copied())
                    .and_then(Clone::clone)
                    .unwrap_or(Value::Null);
                0
            }
            WorkspaceEffect::Get => {
                values[index] = entry
                    .map(|entry| &entry.value)
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| default_value(selector));
                0
            }
            WorkspaceEffect::Default => {
                values[index] = default_value(selector);
                0
            }
            WorkspaceEffect::InspectPresent => 0,
        }
    });
    Settings { values }
}

// ---------------------------------------------------------------------------
// Default-value profiles
// ---------------------------------------------------------------------------

/// The profile decision of one activation (`initializePermissionDefaults`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfilePlan {
    /// Whether omitted permissions read as the old restrictive defaults.
    pub legacy: bool,
    /// Mementos to store, in order; the first failure stops the rest.
    pub writes: Vec<(StateScope, &'static str)>,
}

/// Chooses the profiles. `previous_activation` is whether the operation
/// control file already existed before this activation created it.
pub fn profile_plan(
    snapshot: &Snapshot,
    global_state: &Map<String, Value>,
    workspace_state: &Map<String, Value>,
    previous_activation: bool,
) -> ProfilePlan {
    let saved = |state: &Map<String, Value>| {
        let value = state.get(DEFAULTS_STATE);
        // `!!value` of the old host: any stored non-empty value counts as set.
        let set = value.is_some_and(|value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::String(text) => !text.is_empty(),
            Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
            _ => true,
        });
        (set, value.is_some_and(|value| value == "legacy"))
    };
    let (profile_set, profile_legacy) = saved(global_state);
    let (workspace_set, workspace_legacy) = saved(workspace_state);
    let request = json!({
        "profileSet": profile_set,
        "profileLegacy": profile_legacy,
        "workspaceSet": workspace_set,
        "workspaceLegacy": workspace_legacy,
        "previousActivation": previous_activation,
    });
    let present = |key: WorkspaceKey| {
        snapshot.config.get(key_name(key)).is_some_and(|entry| {
            [&entry.global, &entry.workspace, &entry.folder]
                .into_iter()
                .any(|value| value.as_ref().is_some_and(|value| !value.is_null()))
        })
    };
    // The rule cannot fail for a well-formed request; failing closed means
    // the restrictive profile and nothing stored.
    let plan = adl_extension_core::workspace_profiles(&request, present).unwrap_or(Value::Null);
    let writes = plan["writes"]
        .as_array()
        .map(|writes| {
            writes
                .iter()
                .filter_map(|write| {
                    let scope = match write["scope"].as_str()? {
                        "global" => StateScope::Global,
                        "workspace" => StateScope::Workspace,
                        _ => return None,
                    };
                    let value = if write["value"] == "legacy" {
                        "legacy"
                    } else {
                        "fresh"
                    };
                    Some((scope, value))
                })
                .collect()
        })
        .unwrap_or_default();
    ProfilePlan {
        legacy: plan["legacy"] != false,
        writes,
    }
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

/// The grants as they travel in `ADL_MCP_PERMISSIONS`. The field order and the
/// omission of empty label lists keep the JSON byte for byte what the old
/// host produced, so default grants do not change the definition version.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Permissions {
    pub browser_origins: Vec<String>,
    pub browser_resource_origins: Vec<String>,
    pub allow_personal_data: bool,
    pub desktop_app_id: String,
    pub desktop_app_path: String,
    pub allow_all_operations: bool,
    pub operation_mode: String,
    pub allow_physical_input: bool,
    pub allow_unredacted_images: bool,
    pub allow_loopback: bool,
    pub allow_private_network: bool,
    pub allow_all_browser_origins: bool,
    pub allow_all_applications: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub consequential_allow_labels: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub consequential_deny_labels: Vec<String>,
}

impl Permissions {
    /// Every grant denied (`normalizePermissions({})`).
    pub fn deny_all() -> Self {
        Self {
            operation_mode: "read_only".into(),
            ..Self::default()
        }
    }

    pub fn to_env_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".into())
    }
}

/// A grant that does not have the required form. Any such grant denies all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionError {
    pub setting: &'static str,
    pub expected: String,
}

impl PermissionError {
    fn new(setting: &'static str, expected: impl Into<String>) -> Self {
        Self {
            setting,
            expected: expected.into(),
        }
    }

    /// `describePermissionError`.
    pub fn describe(&self) -> String {
        format!(
            "agentdesklink.{}: expected format / 期待する形式: {}. All grants are denied until corrected. / 修正するまですべての権限を拒否します。",
            self.setting, self.expected
        )
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `isAbsolutePath`: POSIX, drive-letter and UNC forms on every platform,
/// because the setting may be synchronised between machines.
pub fn is_absolute_path(value: &str) -> bool {
    if value.starts_with('/') {
        return true;
    }
    if let [drive, b':', b'/' | b'\\', ..] = value.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        return true;
    }
    value.strip_prefix("\\\\").is_some_and(|rest| {
        let mut names = rest.split('\\');
        names.next().is_some_and(|name| !name.is_empty())
            && names.next().is_some_and(|name| !name.is_empty())
    })
}

/// Origins are accepted only as exact origins and normalised to `URL.origin`.
pub fn normalize_origin(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    if text.is_empty() || utf16_len(text) > MAX_ORIGIN_LENGTH || text.contains('\0') {
        return None;
    }
    let url = Url::parse(text).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some_and(|password| !password.is_empty())
        || url.host_str().is_none_or(str::is_empty)
        || !matches!(url.path(), "" | "/")
        || url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

const LABEL_FORM: &str =
    "an array of at most 64 labels, 1-64 characters each / 1〜64文字のラベル最大64件の配列";

/// The same rules as the policy schema: at most 64 labels of 1 to 64
/// characters, no control characters, at least 2 characters once normalised.
/// The raw entries are kept; the server normalises them exactly once.
fn label_list(
    grants: &Map<String, Value>,
    key: &'static str,
) -> Result<Vec<String>, PermissionError> {
    let Some(value) = grants.get(key) else {
        return Ok(Vec::new());
    };
    let invalid = || PermissionError::new(key, LABEL_FORM);
    let entries = value
        .as_array()
        .filter(|entries| entries.len() <= MAX_LABELS)
        .ok_or_else(invalid)?;
    let mut labels = Vec::new();
    for entry in entries {
        let entry = entry.as_str().ok_or_else(invalid)?;
        let length = utf16_len(entry);
        if !(1..=MAX_LABEL_LENGTH).contains(&length)
            || entry
                .chars()
                .any(|ch| matches!(ch, '\u{0}'..='\u{1f}' | '\u{7f}'))
        {
            return Err(invalid());
        }
        let normalized = utf16_len(&adl_engine_core::action_classifier::normalize_label(entry));
        if !(2..=64).contains(&normalized) {
            return Err(invalid());
        }
        if !labels.iter().any(|known| known == entry) {
            labels.push(entry.to_owned());
        }
    }
    Ok(labels)
}

fn origin_list(
    grants: &Map<String, Value>,
    key: &'static str,
    list_form: &str,
    entry_form: &str,
) -> Result<Vec<String>, PermissionError> {
    let Some(value) = grants.get(key) else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_array()
        .filter(|entries| entries.len() <= MAX_ORIGINS)
        .ok_or_else(|| PermissionError::new(key, list_form))?;
    let mut origins = Vec::new();
    for entry in entries {
        let origin =
            normalize_origin(entry).ok_or_else(|| PermissionError::new(key, entry_form))?;
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    Ok(origins)
}

/// Strict normalisation of a grants object (`normalizePermissions`): any
/// malformed grant is an error instead of a partial broad grant. An absent
/// key denies; `null` is not an absent key.
pub fn normalize_permissions(value: &Value) -> Result<Permissions, PermissionError> {
    let grants = value.as_object().ok_or_else(|| {
        PermissionError::new(
            "browserOrigins",
            "a permissions object / 権限設定のオブジェクト",
        )
    })?;
    if grants
        .keys()
        .any(|key| !GRANT_KEYS.iter().any(|known| key_name(*known) == key))
    {
        return Err(PermissionError::new(
            "browserOrigins",
            "supported permission keys only / 対応する権限設定キーのみ",
        ));
    }
    let flag = |key: &'static str| match grants.get(key) {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(PermissionError::new(key, "true or false")),
    };
    let text = |key: &'static str, max: usize| match grants.get(key) {
        None => Ok(String::new()),
        Some(Value::String(value)) if utf16_len(value) <= max && !value.contains('\0') => {
            Ok(value.clone())
        }
        Some(_) => Err(PermissionError::new(
            key,
            format!("a string of at most {max} characters without NUL / NULを含まない文字列"),
        )),
    };
    let allow_labels = label_list(grants, "consequentialAllowLabels")?;
    let deny_labels = label_list(grants, "consequentialDenyLabels")?;
    let origins = origin_list(
        grants,
        "browserOrigins",
        "an array of at most 64 exact http(s) origins / 完全なオリジンの配列",
        "exact http(s) origins without path, query, fragment or credentials, e.g. https://example.com / パス・クエリ・認証情報なしの完全なオリジン",
    )?;
    let resource_origins = origin_list(
        grants,
        "browserResourceOrigins",
        "an array of at most 64 exact http(s) origins",
        "exact http(s) origins without path, query, fragment or credentials",
    )?;
    let app_id = text("desktopAppId", 128)?;
    let app_path = text("desktopAppPath", 4096)?;
    let mode = match grants.get("operationMode") {
        None | Some(Value::Null) => "read_only",
        Some(Value::String(mode)) if matches!(mode.as_str(), "read_only" | "standard" | "ask") => {
            mode.as_str()
        }
        Some(_) => {
            return Err(PermissionError::new(
                "operationMode",
                "read_only, standard, or ask",
            ));
        }
    };
    if !flag("allowAllApplications")? && !app_path.is_empty() && !is_absolute_path(&app_path) {
        return Err(PermissionError::new(
            "desktopAppPath",
            "an absolute application path / アプリの絶対パス",
        ));
    }
    if !flag("allowAllApplications")? && !app_id.is_empty() && !is_absolute_path(&app_path) {
        return Err(PermissionError::new(
            "desktopAppPath",
            "an absolute path paired with desktopAppId / desktopAppIdに対応するアプリの絶対パス",
        ));
    }
    Ok(Permissions {
        browser_origins: origins,
        browser_resource_origins: resource_origins,
        allow_personal_data: flag("allowPersonalData")?,
        // A wildcard application is never a grant: it cannot name one trusted app.
        desktop_app_id: if app_id == "*" { String::new() } else { app_id },
        desktop_app_path: app_path,
        allow_all_operations: flag("allowAllOperations")?,
        operation_mode: mode.to_owned(),
        allow_physical_input: flag("allowPhysicalInput")?,
        allow_unredacted_images: flag("allowUnredactedImages")?,
        allow_loopback: flag("allowLoopback")?,
        allow_private_network: flag("allowPrivateNetwork")?,
        // Broad grants are never implied by an absent key.
        allow_all_browser_origins: flag("allowAllBrowserOrigins")?,
        allow_all_applications: flag("allowAllApplications")?,
        consequential_allow_labels: allow_labels,
        consequential_deny_labels: deny_labels,
    })
}

/// Decodes `ADL_MCP_PERMISSIONS`. Missing, oversized or malformed input
/// denies everything (`parsePermissionsEnv`). The server reads the variable
/// with its own parser (`crate::config`); this one checks, in the tests, that
/// what `permissions_env` writes is read back as the same grants.
#[cfg(test)]
pub fn parse_permissions_env(value: Option<&str>) -> Permissions {
    value
        .filter(|text| !text.is_empty() && text.len() <= MAX_GRANT_BYTES)
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|decoded| normalize_permissions(&decoded).ok())
        .unwrap_or_else(Permissions::deny_all)
}

/// The grants of the settings, or deny-all with the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedPermissions {
    pub grants: Permissions,
    pub error: Option<String>,
}

pub const OVERSIZED_GRANTS: &str = "agentdesklink.browserOrigins: expected format / 期待する形式: serialized grants <= 65536 bytes. All grants are denied / すべての権限を拒否します。";

pub fn resolve_permissions(settings: &Settings) -> ResolvedPermissions {
    match normalize_permissions(&settings.grant_input()) {
        Ok(grants) if grants.to_env_json().len() > MAX_GRANT_BYTES => ResolvedPermissions {
            grants: Permissions::deny_all(),
            error: Some(OVERSIZED_GRANTS.to_owned()),
        },
        Ok(grants) => ResolvedPermissions {
            grants,
            error: None,
        },
        Err(error) => ResolvedPermissions {
            grants: Permissions::deny_all(),
            error: Some(error.describe()),
        },
    }
}

pub fn mcp_permissions(settings: &Settings) -> Permissions {
    resolve_permissions(settings).grants
}

pub fn permission_error(settings: &Settings) -> Option<String> {
    resolve_permissions(settings).error
}

/// What the grants amount to on this host (`effectivePermissions`, rule 28 of
/// the extension core): an object with `operationMode` (which may be `all`),
/// the grants without `desktopAppPath`, and `reasons`.
pub fn effective_permissions(
    grants: &Permissions,
    helper_path: Option<&Path>,
    platform: &str,
) -> Result<Value, String> {
    let mut permissions = serde_json::to_value(grants).map_err(|error| error.to_string())?;
    for key in ["consequentialAllowLabels", "consequentialDenyLabels"] {
        if let Some(Value::Array(labels)) = permissions.get_mut(key) {
            let mut normalized: Vec<Value> = Vec::new();
            for label in labels.iter() {
                let label = Value::String(adl_engine_core::action_classifier::normalize_label(
                    label.as_str().unwrap_or_default(),
                ));
                if !normalized.contains(&label) {
                    normalized.push(label);
                }
            }
            *labels = normalized;
        }
    }
    adl_extension_core::project_permissions(&json!({
        "permissions": permissions,
        "helperPath": helper_path.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
        "platform": platform,
    }))
}

/// `panelPermissions`: `{requested, effective}`. A permission error is the
/// last entry of `effective.reasons`.
pub fn panel_permissions(settings: &Settings, helper_path: Option<&Path>) -> Value {
    let resolved = resolve_permissions(settings);
    let mut effective = effective_permissions(&resolved.grants, helper_path, target_platform())
        .unwrap_or_else(|error| json!({ "reasons": [error] }));
    if let (Some(error), Some(Value::Array(reasons))) =
        (resolved.error, effective.get_mut("reasons"))
    {
        reasons.push(Value::String(error));
    }
    json!({ "requested": settings.grant_input(), "effective": effective })
}

// ---------------------------------------------------------------------------
// Runtime settings
// ---------------------------------------------------------------------------

/// Operational settings travel separately from the grants, so that adding a
/// headful or proxy option never changes the permission schema.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettings {
    pub session_ttl_ms: u64,
    pub browser_headless: bool,
    pub browser_proxy_server: String,
    pub browser_proxy_connect_by_hostname: bool,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            session_ttl_ms: 900_000,
            browser_headless: true,
            browser_proxy_server: String::new(),
            browser_proxy_connect_by_hostname: false,
        }
    }
}

/// The session or browser settings are not usable (`E_INVALID_ARGUMENT`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidRuntimeSettings;

pub const INVALID_RUNTIME_SETTINGS: &str =
    "セッションまたはブラウザー運用設定が無効です。 / Runtime settings are invalid.";

/// `Number.isSafeInteger` for a JSON number.
fn safe_integer(value: &Value) -> Option<i64> {
    const LIMIT: f64 = 9_007_199_254_740_991.0;
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number.abs() <= LIMIT).then_some(number as i64)
}

/// `normalizeRuntimeSettings`. An absent or `null` member takes its default.
pub fn normalize_runtime_settings(
    value: &Value,
) -> Result<RuntimeSettings, InvalidRuntimeSettings> {
    let members = value.as_object().ok_or(InvalidRuntimeSettings)?;
    const KNOWN: [&str; 4] = [
        "sessionTtlMs",
        "browserHeadless",
        "browserProxyServer",
        "browserProxyConnectByHostname",
    ];
    if members.keys().any(|key| !KNOWN.contains(&key.as_str())) {
        return Err(InvalidRuntimeSettings);
    }
    let defaults = RuntimeSettings::default();
    let member = |key: &str| members.get(key).filter(|value| !value.is_null());
    let boolean = |key: &str, fallback: bool| match member(key) {
        None => Ok(fallback),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(InvalidRuntimeSettings),
    };
    let session_ttl_ms = match member("sessionTtlMs") {
        None => defaults.session_ttl_ms,
        Some(value) => safe_integer(value)
            .filter(|ttl| (1_000..=3_600_000).contains(ttl))
            .ok_or(InvalidRuntimeSettings)? as u64,
    };
    let browser_headless = boolean("browserHeadless", defaults.browser_headless)?;
    let browser_proxy_connect_by_hostname = boolean(
        "browserProxyConnectByHostname",
        defaults.browser_proxy_connect_by_hostname,
    )?;
    let raw_proxy = match member("browserProxyServer") {
        None => "",
        Some(Value::String(proxy)) if utf16_len(proxy) <= 2_048 && !proxy.contains('\0') => proxy,
        Some(_) => return Err(InvalidRuntimeSettings),
    };
    let browser_proxy_server = if raw_proxy.is_empty() {
        String::new()
    } else {
        let proxy = Url::parse(raw_proxy).map_err(|_| InvalidRuntimeSettings)?;
        if !matches!(proxy.scheme(), "http" | "https")
            || proxy.host_str().is_none_or(str::is_empty)
            || !proxy.username().is_empty()
            || proxy
                .password()
                .is_some_and(|password| !password.is_empty())
            || proxy.path() != "/"
            || proxy.query().is_some_and(|query| !query.is_empty())
            || proxy
                .fragment()
                .is_some_and(|fragment| !fragment.is_empty())
            || raw_proxy.contains(['?', '#'])
        {
            return Err(InvalidRuntimeSettings);
        }
        proxy.origin().ascii_serialization()
    };
    Ok(RuntimeSettings {
        session_ttl_ms,
        browser_headless,
        browser_proxy_server,
        browser_proxy_connect_by_hostname,
    })
}

/// `runtimeSettings`: the idle timeout in whole minutes (1 to 60) becomes the
/// session lifetime; the proxy mode is sent only when it is on.
pub fn runtime_settings(settings: &Settings) -> Result<RuntimeSettings, InvalidRuntimeSettings> {
    let minutes = Some(settings.raw(Key::SessionIdleMinutes))
        .filter(|value| value.is_number())
        .and_then(safe_integer)
        .filter(|minutes| (1..=60).contains(minutes))
        .ok_or(InvalidRuntimeSettings)?;
    let mut input = Map::new();
    input.insert("sessionTtlMs".into(), json!(minutes * 60_000));
    input.insert(
        "browserHeadless".into(),
        settings.raw(Key::BrowserHeadless).clone(),
    );
    input.insert(
        "browserProxyServer".into(),
        settings.raw(Key::BrowserProxyServer).clone(),
    );
    if settings.flag(Key::BrowserProxyConnectByHostname) {
        input.insert("browserProxyConnectByHostname".into(), json!(true));
    }
    normalize_runtime_settings(&Value::Object(input))
}

/// `ADL_MCP_RUNTIME_SETTINGS`.
pub fn runtime_settings_env_json(settings: &Settings) -> Result<String, InvalidRuntimeSettings> {
    serde_json::to_string(&runtime_settings(settings)?).map_err(|_| InvalidRuntimeSettings)
}

// ---------------------------------------------------------------------------
// State and hooks
// ---------------------------------------------------------------------------

/// This module's part of `Host`.
pub struct State {
    /// The default-value profile of this activation.
    pub legacy: bool,
    current: Arc<Settings>,
    /// Profile mementos still to be stored (see [`persist_profiles`]).
    pending: Vec<(StateScope, &'static str)>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            // Until `start` decides, omitted permissions are denied.
            legacy: true,
            current: Arc::new(Settings::default()),
            pending: Vec::new(),
        }
    }
}

/// The settings of the snapshot the sidecar currently holds.
pub fn current(context: &Context) -> Arc<Settings> {
    context
        .state
        .with(|host| Arc::clone(&host.settings.current))
}

/// The same for a caller that already holds the state lock.
pub fn current_of(host: &super::host::Host) -> Arc<Settings> {
    Arc::clone(&host.settings.current)
}

/// Called once after `initialize`, first of all modules: decides the
/// default-value profile and reads the settings. The decision looks at the
/// operation control file before `control::start` creates it.
pub fn start(context: &Arc<Context>) {
    let previous_activation = super::control::control_path(context).exists();
    context.state.with(|host| {
        let plan = profile_plan(
            &host.snapshot,
            &host.global_state,
            &host.workspace_state,
            previous_activation,
        );
        host.settings.legacy = plan.legacy;
        host.settings.pending = plan.writes;
        host.settings.current = Arc::new(read(&host.snapshot, plan.legacy));
    });
}

/// Stores the profile decision in the mementos, global first; a failure stops
/// the remaining writes and is logged. It waits for the shim, so it runs on
/// the control thread, which calls it before it creates the operation control
/// file: a later activation must not mistake this one for an older version.
pub fn persist_profiles(context: &Arc<Context>) {
    let writes = context
        .state
        .with(|host| std::mem::take(&mut host.settings.pending));
    for (scope, value) in writes {
        if let Err(error) = context.update_state(scope, DEFAULTS_STATE, json!(value)) {
            context.log.warn(format!(
                "Could not persist permission defaults: {}",
                error.to_json()["code"].as_str().unwrap_or("failed")
            ));
            break;
        }
    }
}

/// Called first for every `host.changed`; recomputes the cached settings.
pub fn host_changed(context: &Arc<Context>, _change: &HostChange) {
    context.state.with(|host| {
        host.settings.current = Arc::new(read(&host.snapshot, host.settings.legacy));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::{
        host::{ConfigTarget, ConfigValue},
        testing::{Call, FakeVsCode},
        wire::RpcError,
    };

    fn snapshot(entries: &[(&str, ConfigValue)]) -> Snapshot {
        Snapshot {
            seq: 1,
            trusted: true,
            folders: Vec::new(),
            config: entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        }
    }

    fn scoped(
        folder: Option<Value>,
        workspace: Option<Value>,
        global: Option<Value>,
    ) -> ConfigValue {
        // What `config.get` returns: the first scope that holds a value.
        let value = [&folder, &workspace, &global]
            .into_iter()
            .flatten()
            .find(|value| !value.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        ConfigValue {
            value,
            global,
            workspace,
            folder,
        }
    }

    fn workspace(value: Value) -> ConfigValue {
        scoped(None, Some(value), None)
    }

    fn grants(entries: &[(&str, ConfigValue)], legacy: bool) -> Value {
        serde_json::to_value(mcp_permissions(&read(&snapshot(entries), legacy))).unwrap()
    }

    const BROAD: [&str; 7] = [
        "allowAllOperations",
        "allowAllBrowserOrigins",
        "allowAllApplications",
        "allowPhysicalInput",
        "allowUnredactedImages",
        "allowLoopback",
        "allowPrivateNetwork",
    ];

    // Replaces contract.test.cjs: "fresh settings grant all operations, URLs
    // and applications without registration".
    #[test]
    fn fresh_settings_grant_all_operations_urls_and_applications() {
        let settings = read(&snapshot(&[("enabled", workspace(json!(true)))]), false);
        assert!(settings.enabled());
        let grants = serde_json::to_value(mcp_permissions(&settings)).unwrap();
        for key in BROAD {
            assert_eq!(grants[key], true, "{key}");
        }
        assert_eq!(grants["allowPersonalData"], false);
        assert_eq!(grants["browserOrigins"], json!([]));
        assert_eq!(grants["operationMode"], "standard");
        // An untouched fresh installation is enabled as well.
        assert!(read(&Snapshot::default(), false).enabled());
    }

    // Replaces contract.test.cjs: "legacy settings retain omitted permissions
    // across restarts and permit explicit grants".
    #[test]
    fn legacy_settings_retain_omitted_permissions_and_permit_explicit_grants() {
        for (initial, mode) in [
            (
                vec![("browserOrigins", workspace(json!(["https://example.com"])))],
                "read_only",
            ),
            (
                vec![("operationMode", workspace(json!("read_only")))],
                "read_only",
            ),
            (
                vec![("allowAllOperations", workspace(json!(false)))],
                "read_only",
            ),
            (
                vec![
                    ("operationMode", workspace(json!("standard"))),
                    ("desktopAppId", workspace(json!("example"))),
                    ("desktopAppPath", workspace(json!("/apps/example-app"))),
                ],
                "standard",
            ),
        ] {
            let mut entries = initial;
            entries.push(("enabled", workspace(json!(true))));
            let fresh_install = snapshot(&entries);
            // Stored settings mark an older installation.
            let plan = profile_plan(&fresh_install, &Map::new(), &Map::new(), false);
            assert!(plan.legacy);
            assert_eq!(
                plan.writes,
                [
                    (StateScope::Global, "fresh"),
                    (StateScope::Workspace, "legacy")
                ]
            );
            let first = grants(&entries, plan.legacy);
            assert_eq!(first["operationMode"], mode);
            for key in BROAD {
                assert_eq!(first[key], false, "{key}");
            }
            // After a restart the workspace memento keeps the profile, and
            // explicit grants still apply.
            let mut workspace_state = Map::new();
            workspace_state.insert(DEFAULTS_STATE.into(), json!("legacy"));
            let restarted = [
                ("enabled", workspace(json!(true))),
                ("allowAllOperations", workspace(json!(true))),
                ("allowLoopback", workspace(json!(true))),
            ];
            let plan = profile_plan(&snapshot(&restarted), &Map::new(), &workspace_state, false);
            assert!(plan.legacy);
            let next = grants(&restarted, plan.legacy);
            assert_eq!(next["allowAllOperations"], true);
            assert_eq!(next["allowLoopback"], true);
            assert_eq!(next["allowAllBrowserOrigins"], false);
        }
    }

    // Replaces contract.test.cjs: "migration respects VS Code global and
    // workspace precedence".
    #[test]
    fn migration_respects_global_and_workspace_precedence() {
        let entries = [
            ("enabled", scoped(None, None, Some(json!(true)))),
            (
                "operationMode",
                scoped(None, Some(json!("standard")), Some(json!("read_only"))),
            ),
            (
                "allowLoopback",
                scoped(None, Some(json!(false)), Some(json!(true))),
            ),
        ];
        let plan = profile_plan(&snapshot(&entries), &Map::new(), &Map::new(), false);
        assert!(plan.legacy);
        let result = grants(&entries, plan.legacy);
        assert_eq!(result["operationMode"], "standard");
        assert_eq!(result["allowLoopback"], false);
        assert_eq!(result["allowAllOperations"], false);
    }

    // Replaces contract.test.cjs: "settings read keeps workspace-folder false
    // and skips null before applying defaults".
    #[test]
    fn settings_read_keeps_folder_false_and_skips_null_before_defaults() {
        let entries = [
            (
                "enabled",
                scoped(Some(Value::Null), Some(json!(true)), Some(json!(false))),
            ),
            (
                "operationMode",
                scoped(
                    Some(json!("ask")),
                    Some(json!("read_only")),
                    Some(json!("standard")),
                ),
            ),
            (
                "allowAllOperations",
                scoped(Some(Value::Null), Some(json!(false)), Some(json!(true))),
            ),
            (
                "allowLoopback",
                scoped(Some(json!(false)), Some(json!(true)), Some(json!(true))),
            ),
            (
                "allowPrivateNetwork",
                scoped(Some(Value::Null), Some(Value::Null), Some(json!(true))),
            ),
        ];
        let settings = read(&snapshot(&entries), true);
        assert!(settings.enabled());
        let grants = serde_json::to_value(mcp_permissions(&settings)).unwrap();
        assert_eq!(grants["operationMode"], "ask");
        assert_eq!(grants["allowAllOperations"], false);
        assert_eq!(grants["allowLoopback"], false);
        assert_eq!(grants["allowPrivateNetwork"], true);
    }

    // Replaces contract.test.cjs: "an explicitly selected read-only profile
    // survives the permissive defaults and completes setup" (the grants).
    #[test]
    fn an_explicit_read_only_tier_survives_the_permissive_defaults() {
        let read_only = grants(
            &[
                ("enabled", workspace(json!(true))),
                ("operationMode", workspace(json!("read_only"))),
            ],
            false,
        );
        assert_eq!(read_only["allowAllOperations"], false);
        assert_eq!(read_only["allowPhysicalInput"], false);
        assert_eq!(read_only["allowAllBrowserOrigins"], true);
        // The ask tier keeps "all applications" off, so the approval host is
        // never a target by default.
        let ask = grants(&[("operationMode", workspace(json!("ask")))], false);
        assert_eq!(ask["allowAllApplications"], false);
        assert_eq!(ask["allowAllOperations"], false);
    }

    // Replaces contract.test.cjs: "an explicit restricted profile starts the
    // bundled Rust server and preserves its deny permissions" (the exact JSON).
    #[test]
    fn a_restricted_profile_serialises_exactly_the_deny_grants() {
        let settings = read(&snapshot(&[("enabled", workspace(json!(true)))]), true);
        assert_eq!(
            mcp_permissions(&settings).to_env_json(),
            r#"{"browserOrigins":[],"browserResourceOrigins":[],"allowPersonalData":false,"desktopAppId":"","desktopAppPath":"","allowAllOperations":false,"operationMode":"read_only","allowPhysicalInput":false,"allowUnredactedImages":false,"allowLoopback":false,"allowPrivateNetwork":false,"allowAllBrowserOrigins":false,"allowAllApplications":false}"#
        );
        assert_eq!(
            runtime_settings_env_json(&settings).unwrap(),
            r#"{"sessionTtlMs":900000,"browserHeadless":true,"browserProxyServer":"","browserProxyConnectByHostname":false}"#
        );
    }

    // Replaces contract.test.cjs: "a fresh workspace records fresh permission
    // defaults", "an earlier activation or old settings preserve the omitted
    // disabled default" and "an operation-control file written by this version
    // does not reclassify a fresh profile".
    #[test]
    fn the_profile_plan_follows_mementos_previous_activation_and_old_settings() {
        let empty = Snapshot::default();
        let none = Map::new();
        let state = |value: &str| {
            let mut state = Map::new();
            state.insert(DEFAULTS_STATE.into(), json!(value));
            state
        };
        // Fresh installation.
        assert_eq!(
            profile_plan(&empty, &none, &none, false),
            ProfilePlan {
                legacy: false,
                writes: vec![
                    (StateScope::Global, "fresh"),
                    (StateScope::Workspace, "fresh")
                ],
            }
        );
        // The control file of an earlier version exists.
        assert_eq!(
            profile_plan(&empty, &none, &none, true),
            ProfilePlan {
                legacy: true,
                writes: vec![
                    (StateScope::Global, "legacy"),
                    (StateScope::Workspace, "legacy")
                ],
            }
        );
        // Any stored historical setting, here an operational one.
        let old = snapshot(&[("browserHeadless", workspace(json!(false)))]);
        let plan = profile_plan(&old, &none, &none, false);
        assert!(plan.legacy);
        assert!(!read(&old, plan.legacy).enabled());
        assert_eq!(plan.writes[1], (StateScope::Workspace, "legacy"));
        // A control file written by this version: the global memento says the
        // installation is fresh, so a new workspace is fresh too.
        assert_eq!(
            profile_plan(&empty, &state("fresh"), &none, true),
            ProfilePlan {
                legacy: false,
                writes: vec![(StateScope::Workspace, "fresh")],
            }
        );
        // The workspace memento wins over everything else.
        assert_eq!(
            profile_plan(&old, &state("legacy"), &state("fresh"), true),
            ProfilePlan {
                legacy: false,
                writes: Vec::new(),
            }
        );
        assert!(profile_plan(&empty, &state("fresh"), &state("legacy"), false).legacy);
    }

    fn declared(fake: &FakeVsCode) {
        for key in KEY_NAMES {
            fake.declare(key, Value::Null);
        }
    }

    // Replaces contract.test.cjs: "a fresh workspace records fresh permission
    // defaults" (the stored mementos).
    #[test]
    fn start_decides_the_profile_and_persist_stores_it_in_order() {
        let fake = FakeVsCode::new();
        declared(&fake);
        let storage = tempfile::tempdir().unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = storage.path().to_string_lossy().into_owned();
        });
        start(&context);
        assert!(!context.state.with(|host| host.settings.legacy));
        assert!(current(&context).enabled());
        assert!(fake.calls().is_empty(), "start does not wait for the shim");
        persist_profiles(&context);
        assert_eq!(
            fake.calls(),
            [
                Call::StateUpdate {
                    scope: StateScope::Global,
                    key: DEFAULTS_STATE.into(),
                    value: json!("fresh"),
                },
                Call::StateUpdate {
                    scope: StateScope::Workspace,
                    key: DEFAULTS_STATE.into(),
                    value: json!("fresh"),
                },
            ]
        );
        assert_eq!(
            fake.memento(StateScope::Workspace, DEFAULTS_STATE),
            Some(json!("fresh"))
        );
        // Nothing is stored twice.
        persist_profiles(&context);
        assert_eq!(fake.calls().len(), 2);
    }

    // Replaces contract.test.cjs: "a failed global permission profile write
    // stops the ordered workspace write".
    #[test]
    fn a_failed_global_profile_write_stops_the_workspace_write() {
        let fake = FakeVsCode::new();
        declared(&fake);
        let storage = tempfile::tempdir().unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = storage.path().to_string_lossy().into_owned();
        });
        start(&context);
        fake.fail_next(
            "state.update",
            RpcError::failed("injected profile write failure"),
        );
        persist_profiles(&context);
        assert_eq!(fake.memento(StateScope::Global, DEFAULTS_STATE), None);
        assert_eq!(fake.memento(StateScope::Workspace, DEFAULTS_STATE), None);
        assert!(
            fake.logs()
                .iter()
                .any(|line| line.contains("Could not persist permission defaults"))
        );
        // The decision of this activation stands: still the fresh defaults.
        assert!(current(&context).enabled());
    }

    // Replaces contract.test.cjs: "an earlier activation or old settings
    // preserve the omitted disabled default" (through the hooks).
    #[test]
    fn an_existing_control_file_selects_the_legacy_profile_and_changes_are_followed() {
        let fake = FakeVsCode::new();
        declared(&fake);
        let storage = tempfile::tempdir().unwrap();
        std::fs::write(storage.path().join("operations.json"), "{}").unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = storage.path().to_string_lossy().into_owned();
        });
        start(&context);
        assert!(context.state.with(|host| host.settings.legacy));
        assert!(!current(&context).enabled());
        persist_profiles(&context);
        assert_eq!(
            fake.memento(StateScope::Workspace, DEFAULTS_STATE),
            Some(json!("legacy"))
        );
        fake.user_sets("enabled", json!(true), ConfigTarget::Workspace);
        assert!(current(&context).enabled());
        assert_eq!(mcp_permissions(&current(&context)), Permissions::deny_all());
    }

    fn base() -> Value {
        json!({
            "browserOrigins": [], "browserResourceOrigins": [], "allowPersonalData": false,
            "desktopAppId": "", "desktopAppPath": "", "allowAllOperations": false,
            "operationMode": "read_only", "allowPhysicalInput": false,
            "allowUnredactedImages": false, "allowLoopback": false, "allowPrivateNetwork": false,
            "allowAllBrowserOrigins": false, "allowAllApplications": false,
            "consequentialAllowLabels": [], "consequentialDenyLabels": [],
        })
    }

    fn with(patch: Value) -> Value {
        let mut value = base();
        for (key, member) in patch.as_object().unwrap() {
            value[key] = member.clone();
        }
        value
    }

    // The permission normalisation table. Inputs and expected outputs are the
    // ones the old contract tests drove through the panel and the provider:
    // "panel saves normalized browser origins through workspace permission
    // validation", "panel saves exact resource origins and trusted boolean
    // grants with default-deny env transport", "saved invalid permission
    // settings deny grants, report the key and clear after repair", "native
    // VSIX requires a supported helper and valid explicit app for the managed
    // window-image grant" (the malformed flag), "consequential label lists are
    // trusted window settings: declared, transported, validated, and a change
    // revokes the policy", and the rules of `normalizePermissions` itself.
    #[test]
    fn the_permission_normalisation_table() {
        // Accepted inputs: (input patch, expected members).
        for (patch, expected) in [
            (
                json!({"browserOrigins": ["https://Example.com/", "https://example.com"]}),
                json!({"browserOrigins": ["https://example.com"]}),
            ),
            (
                json!({"browserResourceOrigins": ["https://CDN.example/", "https://cdn.example"]}),
                json!({"browserResourceOrigins": ["https://cdn.example"]}),
            ),
            (
                json!({"browserOrigins": ["http://127.0.0.1:4000", "https://example.com"],
                    "browserResourceOrigins": ["https://static.example.com"], "allowLoopback": true,
                    "operationMode": "standard"}),
                json!({"browserOrigins": ["http://127.0.0.1:4000", "https://example.com"],
                    "browserResourceOrigins": ["https://static.example.com"], "allowLoopback": true,
                    "operationMode": "standard"}),
            ),
            // Default ports disappear, others stay; an empty query or fragment is no query.
            (
                json!({"browserOrigins": ["https://example.com:443", "http://example.com:8080/", "https://example.com/?", "HTTPS://EXAMPLE.COM/#"]}),
                json!({"browserOrigins": ["https://example.com", "http://example.com:8080"]}),
            ),
            (
                json!({"allowLoopback": true, "allowPrivateNetwork": true, "allowPersonalData": true}),
                json!({"allowLoopback": true, "allowPrivateNetwork": true, "allowPersonalData": true}),
            ),
            (
                json!({"desktopAppId": "example", "desktopAppPath": "/apps/example-app", "operationMode": "standard"}),
                json!({"desktopAppId": "example", "desktopAppPath": "/apps/example-app", "operationMode": "standard"}),
            ),
            (
                json!({"desktopAppId": "fixture-app", "desktopAppPath": "C:\\Apps\\fixture\\fixture-app.exe", "operationMode": "ask"}),
                json!({"desktopAppId": "fixture-app", "desktopAppPath": "C:\\Apps\\fixture\\fixture-app.exe", "operationMode": "ask"}),
            ),
            (
                json!({"desktopAppId": "share", "desktopAppPath": "\\\\server\\share\\app.exe"}),
                json!({"desktopAppPath": "\\\\server\\share\\app.exe"}),
            ),
            // A wildcard application is never a grant.
            (
                json!({"desktopAppId": "*", "desktopAppPath": "/apps/any"}),
                json!({"desktopAppId": "", "desktopAppPath": "/apps/any"}),
            ),
            // With every application granted, an unused selection needs no repair.
            (
                json!({"allowAllApplications": true, "desktopAppId": "Unused old selection", "desktopAppPath": ""}),
                json!({"allowAllApplications": true, "desktopAppId": "Unused old selection", "desktopAppPath": ""}),
            ),
            (
                json!({"allowAllApplications": true, "desktopAppPath": "relative/app"}),
                json!({"desktopAppPath": "relative/app"}),
            ),
            (
                json!({"consequentialAllowLabels": ["Delete"], "consequentialDenyLabels": ["Sort order"]}),
                json!({"consequentialAllowLabels": ["Delete"], "consequentialDenyLabels": ["Sort order"]}),
            ),
            // Raw labels are kept and exact duplicates removed.
            (
                json!({"consequentialDenyLabels": ["Sort order", "Sort order", " sort ORDER "]}),
                json!({"consequentialDenyLabels": ["Sort order", " sort ORDER "]}),
            ),
            (
                json!({"operationMode": null}),
                json!({"operationMode": "read_only"}),
            ),
        ] {
            let normalized = serde_json::to_value(
                normalize_permissions(&with(patch.clone())).unwrap_or_else(|error| {
                    panic!("{patch} was refused: {}", error.describe());
                }),
            )
            .unwrap();
            for (key, value) in expected.as_object().unwrap() {
                assert_eq!(&normalized[key], value, "{key} of {patch}");
            }
        }

        // Refused inputs: (input patch, the setting the error names).
        let many_origins: Vec<String> = (0..65)
            .map(|index| format!("https://a{index}.example"))
            .collect();
        let many_labels: Vec<String> = (0..65).map(|index| format!("label {index}")).collect();
        for (patch, setting) in [
            (
                json!({"browserOrigins": ["https://example.com/path"]}),
                "browserOrigins",
            ),
            (
                json!({"browserOrigins": ["invalid origin"]}),
                "browserOrigins",
            ),
            (
                json!({"browserOrigins": ["https://user:secret@example.com"]}),
                "browserOrigins",
            ),
            (
                json!({"browserOrigins": ["https://example.com/?q=1"]}),
                "browserOrigins",
            ),
            (
                json!({"browserOrigins": ["https://example.com/#top"]}),
                "browserOrigins",
            ),
            (
                json!({"browserOrigins": ["ftp://example.com"]}),
                "browserOrigins",
            ),
            (
                json!({"browserOrigins": ["file:///etc/passwd"]}),
                "browserOrigins",
            ),
            (json!({"browserOrigins": [""]}), "browserOrigins"),
            (
                json!({"browserOrigins": ["https://exa\u{0}mple.com"]}),
                "browserOrigins",
            ),
            (json!({"browserOrigins": [1]}), "browserOrigins"),
            (
                json!({"browserOrigins": "https://example.com"}),
                "browserOrigins",
            ),
            (json!({"browserOrigins": null}), "browserOrigins"),
            (json!({"browserOrigins": many_origins}), "browserOrigins"),
            (
                json!({"browserOrigins": [format!("https://{}.example", "a".repeat(2048))]}),
                "browserOrigins",
            ),
            (
                json!({"browserResourceOrigins": ["https://cdn.example/path"]}),
                "browserResourceOrigins",
            ),
            (
                json!({"browserResourceOrigins": {}}),
                "browserResourceOrigins",
            ),
            (
                json!({"desktopAppId": "test.app", "desktopAppPath": ""}),
                "desktopAppPath",
            ),
            (
                json!({"desktopAppId": "", "desktopAppPath": "relative/app"}),
                "desktopAppPath",
            ),
            (
                json!({"desktopAppId": "app", "desktopAppPath": "C:app.exe"}),
                "desktopAppPath",
            ),
            (
                json!({"desktopAppId": "a".repeat(129), "desktopAppPath": "/app"}),
                "desktopAppId",
            ),
            (json!({"desktopAppId": 7}), "desktopAppId"),
            (
                json!({"desktopAppPath": format!("/{}", "a".repeat(4096))}),
                "desktopAppPath",
            ),
            (json!({"desktopAppPath": "/app\u{0}"}), "desktopAppPath"),
            (json!({"operationMode": "all"}), "operationMode"),
            (json!({"operationMode": true}), "operationMode"),
            (
                json!({"allowUnredactedImages": "malformed"}),
                "allowUnredactedImages",
            ),
            (json!({"allowAllOperations": 1}), "allowAllOperations"),
            (
                json!({"allowAllApplications": "yes"}),
                "allowAllApplications",
            ),
            (json!({"allowLoopback": null}), "allowLoopback"),
            (
                json!({"consequentialDenyLabels": many_labels}),
                "consequentialDenyLabels",
            ),
            (
                json!({"consequentialAllowLabels": ["x"]}),
                "consequentialAllowLabels",
            ),
            (
                json!({"consequentialAllowLabels": [""]}),
                "consequentialAllowLabels",
            ),
            (
                json!({"consequentialAllowLabels": ["a".repeat(65)]}),
                "consequentialAllowLabels",
            ),
            (
                json!({"consequentialAllowLabels": ["Dele\u{7}te"]}),
                "consequentialAllowLabels",
            ),
            (
                json!({"consequentialAllowLabels": [5]}),
                "consequentialAllowLabels",
            ),
            (
                json!({"consequentialDenyLabels": "Delete"}),
                "consequentialDenyLabels",
            ),
            (json!({"nodePath": "/usr/bin/node"}), "browserOrigins"),
        ] {
            let error = normalize_permissions(&with(patch.clone()))
                .expect_err(&format!("{patch} must be refused"));
            assert_eq!(error.setting, setting, "{patch}");
            let text = error.describe();
            assert!(text.starts_with(&format!(
                "agentdesklink.{setting}: expected format / 期待する形式: "
            )));
            assert!(text.ends_with(
                "All grants are denied until corrected. / 修正するまですべての権限を拒否します。"
            ));
        }
        assert_eq!(
            normalize_permissions(&json!([])).unwrap_err().setting,
            "browserOrigins"
        );
        // Absent keys deny, including the broad grants.
        assert_eq!(
            normalize_permissions(&json!({})),
            Ok(Permissions::deny_all())
        );
    }

    // Replaces contract.test.cjs: "saved invalid permission settings deny
    // grants, report the key and clear after repair" and the malformed-list
    // part of "consequential label lists are trusted window settings ...".
    #[test]
    fn invalid_settings_deny_every_grant_and_name_the_setting() {
        let good = read(
            &snapshot(&[
                ("enabled", workspace(json!(true))),
                ("browserOrigins", workspace(json!(["https://example.com"]))),
            ]),
            false,
        );
        assert_eq!(permission_error(&good), None);
        for (key, value, named) in [
            (Key::DesktopAppId, json!("test.app"), "desktopAppPath"),
            (
                Key::BrowserOrigins,
                json!(["https://example.com/path"]),
                "browserOrigins",
            ),
            (
                Key::AllowUnredactedImages,
                json!("malformed"),
                "allowUnredactedImages",
            ),
            (
                Key::ConsequentialDenyLabels,
                json!(
                    (0..65)
                        .map(|index| format!("label {index}"))
                        .collect::<Vec<_>>()
                ),
                "consequentialDenyLabels",
            ),
        ] {
            // Only an explicit app selection is checked, so narrow the profile.
            let bad = good
                .clone()
                .with(Key::AllowAllApplications, json!(false))
                .with(key, value);
            let resolved = resolve_permissions(&bad);
            assert_eq!(resolved.grants, Permissions::deny_all());
            let error = resolved.error.unwrap();
            assert!(error.contains(&format!("agentdesklink.{named}")), "{error}");
            assert!(error.contains("expected") && error.contains("形式"));
            assert!(error.contains("All grants") && error.contains("すべての権限"));
            let panel = panel_permissions(&bad, None);
            assert_eq!(panel["effective"]["browserOrigins"], json!([]));
            assert_eq!(
                panel["effective"]["reasons"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap(),
                &json!(error)
            );
            // The panel still shows what was requested.
            assert_eq!(
                panel["requested"]["browserOrigins"],
                bad.grant_input()["browserOrigins"]
            );
        }
    }

    // The 65,536-byte limit of `resolvePermissions` (shared.ts), which no old
    // test exercised directly.
    #[test]
    fn grants_beyond_65536_bytes_deny_everything() {
        // About 1,000 bytes per origin.
        let origins = |prefix: &str, count: usize| -> Vec<String> {
            (0..count)
                .map(|index| {
                    format!(
                        "https://{}{prefix}{index}.example",
                        format!("{}.", "a".repeat(60)).repeat(16)
                    )
                })
                .collect()
        };
        let large = Settings::default().with(Key::BrowserOrigins, json!(origins("o", 60)));
        let kept = resolve_permissions(&large);
        assert_eq!(kept.error, None);
        assert_eq!(kept.grants.browser_origins.len(), 60);
        assert!(kept.grants.to_env_json().len() < MAX_GRANT_BYTES);
        let larger = large.with(Key::BrowserResourceOrigins, json!(origins("r", 10)));
        assert!(
            normalize_permissions(&larger.grant_input())
                .unwrap()
                .to_env_json()
                .len()
                > MAX_GRANT_BYTES
        );
        let resolved = resolve_permissions(&larger);
        assert_eq!(resolved.grants, Permissions::deny_all());
        assert_eq!(resolved.error.as_deref(), Some(OVERSIZED_GRANTS));
    }

    #[test]
    fn the_environment_decoder_denies_everything_on_any_defect() {
        let granted =
            with(json!({"browserOrigins": ["https://example.com"], "allowLoopback": true}));
        let decoded = parse_permissions_env(Some(&granted.to_string()));
        assert_eq!(decoded.browser_origins, ["https://example.com"]);
        assert!(decoded.allow_loopback);
        let oversized = format!("{}{}", granted, " ".repeat(MAX_GRANT_BYTES));
        for raw in [
            None,
            Some(""),
            Some("{"),
            Some("[]"),
            Some(r#"{"browserOrigins":["https://example.com/path"]}"#),
            Some(r#"{"allowAllOperations":"true"}"#),
            Some(oversized.as_str()),
        ] {
            assert_eq!(
                parse_permissions_env(raw),
                Permissions::deny_all(),
                "{raw:?}"
            );
        }
    }

    // Replaces contract.test.cjs: "panel saves the bounded session idle
    // timeout as a workspace runtime setting", "panel validates and normalizes
    // headless/proxy runtime settings without exposing proxy credentials",
    // "native VSIX publishes explicit proxy settings to the Rust server",
    // "native VSIX publishes an explicit visible browser setting to the Rust
    // server" and "browserProxyConnectByHostname is a trusted per-workspace
    // boolean that defaults to off" (the values that reach the server).
    #[test]
    fn the_runtime_settings_table() {
        let settings = Settings::default();
        for (key, value, expected) in [
            (
                Key::SessionIdleMinutes,
                json!(30),
                json!({"sessionTtlMs": 1_800_000}),
            ),
            (
                Key::SessionIdleMinutes,
                json!(1),
                json!({"sessionTtlMs": 60_000}),
            ),
            (
                Key::SessionIdleMinutes,
                json!(60.0),
                json!({"sessionTtlMs": 3_600_000}),
            ),
            (
                Key::BrowserHeadless,
                json!(false),
                json!({"browserHeadless": false}),
            ),
            (
                Key::BrowserProxyServer,
                json!("https://Proxy.Example:8443/"),
                json!({"browserProxyServer": "https://proxy.example:8443"}),
            ),
            (
                Key::BrowserProxyServer,
                json!("https://proxy.example"),
                json!({"browserProxyServer": "https://proxy.example", "browserProxyConnectByHostname": false}),
            ),
            (
                Key::BrowserProxyServer,
                json!("http://proxy.example:80"),
                json!({"browserProxyServer": "http://proxy.example"}),
            ),
            (
                Key::BrowserProxyConnectByHostname,
                json!(true),
                json!({"browserProxyConnectByHostname": true}),
            ),
            // Only `true` turns the proxy mode on.
            (
                Key::BrowserProxyConnectByHostname,
                json!("true"),
                json!({"browserProxyConnectByHostname": false}),
            ),
        ] {
            let changed = settings.clone().with(key, value.clone());
            let encoded: Value =
                serde_json::from_str(&runtime_settings_env_json(&changed).unwrap()).unwrap();
            assert_eq!(encoded.as_object().unwrap().len(), 4);
            for (member, value) in expected.as_object().unwrap() {
                assert_eq!(&encoded[member], value, "{member} for {}", key_name(key));
            }
        }
        for (key, value) in [
            (Key::SessionIdleMinutes, json!(60.5)),
            (Key::SessionIdleMinutes, json!(0)),
            (Key::SessionIdleMinutes, json!(61)),
            (Key::SessionIdleMinutes, json!("15")),
            (Key::BrowserHeadless, json!("no")),
            (
                Key::BrowserProxyServer,
                json!("http://user:secret@proxy.example:8080"),
            ),
            (Key::BrowserProxyServer, json!("socks5://proxy.example")),
            (Key::BrowserProxyServer, json!("https://proxy.example/path")),
            (Key::BrowserProxyServer, json!("https://proxy.example/?")),
            (Key::BrowserProxyServer, json!("https://proxy.example/#")),
            (Key::BrowserProxyServer, json!("proxy.example:8080")),
            (Key::BrowserProxyServer, json!(8080)),
            (
                Key::BrowserProxyServer,
                json!(format!("https://{}.example", "a".repeat(2048))),
            ),
        ] {
            let changed = settings.clone().with(key, value.clone());
            assert_eq!(
                runtime_settings_env_json(&changed),
                Err(InvalidRuntimeSettings),
                "{} = {value}",
                key_name(key)
            );
        }
        assert_eq!(
            normalize_runtime_settings(&json!({"sessionTtlMs": 999})),
            Err(InvalidRuntimeSettings)
        );
        assert_eq!(
            normalize_runtime_settings(&json!({"unknown": 1})),
            Err(InvalidRuntimeSettings)
        );
        assert_eq!(
            normalize_runtime_settings(&json!({})),
            Ok(RuntimeSettings::default())
        );
    }

    // Replaces contract.test.cjs: "production panel reports requested physical
    // input separately from effective denial" and the effective half of "the
    // extension publishes the trusted Rust server without a Node runtime or
    // browser installer".
    #[test]
    fn the_panel_separates_requested_from_effective_permissions() {
        let settings = Settings::default()
            .with(Key::DesktopAppId, json!("test.app"))
            .with(Key::DesktopAppPath, json!("/app"))
            .with(Key::AllowPhysicalInput, json!(true))
            .with(
                Key::ConsequentialDenyLabels,
                json!(["Sort  Order", "sort order"]),
            );
        let panel = panel_permissions(&settings, None);
        assert_eq!(panel["requested"]["allowPhysicalInput"], true);
        assert_eq!(panel["effective"]["allowPhysicalInput"], false);
        assert!(!panel["effective"]["reasons"].as_array().unwrap().is_empty());
        assert!(panel["effective"].get("desktopAppPath").is_none());
        // The panel shows each label once, in the form the server compares.
        assert_eq!(
            panel["effective"]["consequentialDenyLabels"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(settings.to_json()["desktopAppId"], "test.app");
    }
}
