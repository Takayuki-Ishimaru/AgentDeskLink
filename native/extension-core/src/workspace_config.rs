use crate::Reply;
use serde_json::{Value, json};

/// A VS Code setting the extension reads, in the host's numbering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Enabled,
    SyncClients,
    AutoUpdate,
    CheckForUpdates,
    SessionIdleMinutes,
    BrowserHeadless,
    BrowserProxyServer,
    BrowserProxyConnectByHostname,
    OperationMode,
    BrowserOrigins,
    BrowserResourceOrigins,
    AllowPersonalData,
    DesktopAppId,
    DesktopAppPath,
    AllowAllOperations,
    AllowPhysicalInput,
    AllowUnredactedImages,
    AllowLoopback,
    AllowPrivateNetwork,
    AllowAllBrowserOrigins,
    AllowAllApplications,
    ConsequentialAllowLabels,
    ConsequentialDenyLabels,
}

/// What the host is asked to do for one setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Inspect,
    Select,
    Get,
    Default,
    InspectPresent,
}

/// The fallback the host applies when a setting is not set explicitly.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DefaultValue {
    False,
    True,
    Standard,
    ReadOnly,
    IdleMinutes,
    EmptyString,
    EmptyArray,
}

const TRUE_CODE: u32 = 2;
const ASK_CODE: u32 = 3;

/// The settings source of a caller that supplies none: nothing is set. The
/// sidecar reads through `read_with` and `profiles_with`.
fn host(effect: Effect, key: Key, selector: u32) -> u32 {
    let _ = (effect as u32, key as u32, selector);
    0
}

impl Key {
    pub fn code(self) -> u32 {
        self as u32
    }
}

impl Effect {
    pub fn code(self) -> u32 {
        self as u32
    }
}

impl DefaultValue {
    pub fn code(self) -> u32 {
        self as u32
    }
}

struct Read<F> {
    legacy: bool,
    effect: F,
}

impl<F: FnMut(Effect, Key, u32) -> u32> Read<F> {
    fn explicit(&mut self, key: Key) -> Option<(u32, u32)> {
        let choices = (self.effect)(Effect::Inspect, key, 0);
        // Workspace folder, workspace and global, two bits per scope.
        (0..3).find_map(|scope| {
            let code = (choices >> (scope * 2)) & 3;
            (code != 0).then_some((scope, code))
        })
    }

    fn setting(&mut self, key: Key, fallback: DefaultValue) {
        (self.effect)(Effect::Get, key, fallback as u32);
    }

    fn permission(&mut self, key: Key, fresh: DefaultValue, legacy: DefaultValue) {
        if let Some((scope, _)) = self.explicit(key) {
            (self.effect)(Effect::Select, key, scope);
        } else {
            let fallback = if self.legacy { legacy } else { fresh };
            (self.effect)(Effect::Default, key, fallback as u32);
        }
    }

    fn read(&mut self) {
        use DefaultValue::*;
        let mode = self.explicit(Key::OperationMode).map(|(_, code)| code);
        let allow_all =
            self.explicit(Key::AllowAllOperations).map(|(_, code)| code) == Some(TRUE_CODE);
        self.permission(Key::Enabled, True, False);
        self.setting(Key::SyncClients, False);
        self.setting(Key::AutoUpdate, True);
        self.setting(Key::CheckForUpdates, True);
        self.setting(Key::SessionIdleMinutes, IdleMinutes);
        self.setting(Key::BrowserHeadless, True);
        self.setting(Key::BrowserProxyServer, EmptyString);
        self.setting(Key::BrowserProxyConnectByHostname, False);
        self.permission(Key::OperationMode, Standard, ReadOnly);
        self.setting(Key::BrowserOrigins, EmptyArray);
        self.setting(Key::BrowserResourceOrigins, EmptyArray);
        self.setting(Key::AllowPersonalData, False);
        self.setting(Key::DesktopAppId, EmptyString);
        self.setting(Key::DesktopAppPath, EmptyString);
        self.permission(Key::AllowAllOperations, boolean(mode.is_none()), False);
        self.permission(
            Key::AllowPhysicalInput,
            boolean(mode.is_none() || allow_all),
            False,
        );
        self.permission(Key::AllowUnredactedImages, True, False);
        self.permission(Key::AllowLoopback, True, False);
        self.permission(Key::AllowPrivateNetwork, True, False);
        self.permission(Key::AllowAllBrowserOrigins, True, False);
        self.permission(
            Key::AllowAllApplications,
            boolean(mode != Some(ASK_CODE) || allow_all),
            False,
        );
        self.setting(Key::ConsequentialAllowLabels, EmptyArray);
        self.setting(Key::ConsequentialDenyLabels, EmptyArray);
    }
}

fn boolean(value: bool) -> DefaultValue {
    if value {
        DefaultValue::True
    } else {
        DefaultValue::False
    }
}

pub fn run(request: &Value) -> Reply {
    read_with(request["legacy"] == true, host);
    Ok(json!(true))
}

/// Read every setting through `effect`, in the order the host protocol defines.
///
/// `Inspect` must return two bits per scope (folder, workspace, global);
/// the other effects are applied by the caller and their return values ignored.
pub fn read_with(legacy: bool, effect: impl FnMut(Effect, Key, u32) -> u32) {
    Read { legacy, effect }.read();
}

pub fn profiles(request: &Value) -> Reply {
    profiles_with(request, |key| host(Effect::InspectPresent, key, 0) != 0)
}

/// Choose the default-value profiles. `present` reports whether a historical setting is stored
/// anywhere; it is called in the historical order and stops at the first `true`.
pub fn profiles_with(request: &Value, mut present: impl FnMut(Key) -> bool) -> Reply {
    use Key::*;
    // Keep the historical settings that indicate an older installation,
    // including the exact short-circuit order of the host inspection calls.
    let existing = [
        Enabled,
        SyncClients,
        OperationMode,
        AllowAllOperations,
        BrowserOrigins,
        BrowserResourceOrigins,
        DesktopAppId,
        DesktopAppPath,
        AllowPhysicalInput,
        AllowUnredactedImages,
        AllowLoopback,
        AllowPrivateNetwork,
        AllowPersonalData,
        SessionIdleMinutes,
        BrowserHeadless,
        BrowserProxyServer,
        BrowserProxyConnectByHostname,
        ConsequentialAllowLabels,
        ConsequentialDenyLabels,
        AutoUpdate,
        CheckForUpdates,
    ]
    .into_iter()
    .any(&mut present);
    let profile_set = request["profileSet"] == true;
    let workspace_set = request["workspaceSet"] == true;
    let prior =
        request["profileLegacy"] == true || (!profile_set && request["previousActivation"] == true);
    let legacy = if workspace_set {
        request["workspaceLegacy"] == true
    } else {
        prior || existing
    };
    let mut writes = Vec::with_capacity(2);
    if !profile_set {
        writes.push(json!({ "scope": "global", "value": profile(prior) }));
    }
    if !workspace_set {
        writes.push(json!({ "scope": "workspace", "value": profile(legacy) }));
    }
    Ok(json!({ "legacy": legacy, "writes": writes }))
}

fn profile(legacy: bool) -> &'static str {
    if legacy { "legacy" } else { "fresh" }
}
