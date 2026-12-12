use super::{
    CompatibilityBrowserTarget, Lifecycle, Limits, NativeConfig, NativeDesktop, OperationMode,
    browser_url,
};
use crate::{desktop::input::InputPolicy, desktop_visual::VisualPermission, visual_store::Crop};
use adl_chromium_driver::{GestureKind, GestureSurface, SelectorAction, SelectorRule};
use serde::Deserialize;
use std::{collections::BTreeSet, env, path::PathBuf, time::Duration};

const DEFAULT_TOKEN_BUDGET: usize = 1_800;

pub(super) fn uses_legacy_fields(bytes: &[u8]) -> bool {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice(bytes) else {
        return false;
    };
    fields.keys().any(|field| {
        matches!(
            field.as_str(),
            "allowedOrigins"
                | "resourceOrigins"
                | "browserTargets"
                | "auditPath"
                | "windows"
                | "macos"
                | "linux"
                | "allowAllOperations"
                | "allowAllBrowserOrigins"
                | "allowPersonalData"
                | "allowPrivateNetwork"
                | "restrictTargets"
                | "operationMode"
                | "maxSessions"
                | "maxBatchSteps"
                | "defaultTokenBudget"
                | "maxElements"
                | "actionTimeoutMs"
                | "startupTimeoutMs"
        )
    })
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct CompatibilityConfig {
    allowed_origins: Vec<String>,
    resource_origins: Vec<String>,
    allow_loopback: bool,
    browser_headless: Option<bool>,
    browser_proxy_server: Option<String>,
    browser_proxy_connect_by_hostname: bool,
    consequential_allow_labels: Vec<String>,
    consequential_deny_labels: Vec<String>,
    session_ttl_ms: Option<u64>,
    operation_mode: Option<OperationMode>,
    windows: Option<CompatibilityDesktop>,
    macos: Option<CompatibilityDesktop>,
    linux: Option<CompatibilityDesktop>,
    browser_targets: Vec<CompatibilityTarget>,
    #[serde(deserialize_with = "present_audit_path")]
    audit_path: Option<String>,
    allow_all_operations: bool,
    allow_all_browser_origins: bool,
    allow_personal_data: bool,
    allow_private_network: bool,
    restrict_targets: bool,
    max_sessions: Option<usize>,
    max_batch_steps: Option<usize>,
    default_token_budget: Option<usize>,
    max_elements: Option<usize>,
    #[serde(deserialize_with = "non_null")]
    action_timeout_ms: Option<usize>,
    #[serde(deserialize_with = "non_null")]
    startup_timeout_ms: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityTarget {
    id: String,
    label: String,
    url: String,
    classification: Classification,
    #[serde(default, deserialize_with = "present_controls")]
    controls: Option<Vec<CompatibilityControl>>,
    #[serde(default, deserialize_with = "non_null")]
    visual: Option<CompatibilityBrowserVisual>,
    #[serde(default, deserialize_with = "non_null")]
    gestures: Option<CompatibilityGestures>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityGestures {
    enabled: bool,
    surfaces: Vec<CompatibilityGestureSurface>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityGestureSurface {
    id: String,
    selector: String,
    kinds: Vec<CompatibilityGestureKind>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum CompatibilityGestureKind {
    Drag,
    Swipe,
}

impl CompatibilityGestures {
    /// The legacy rules: 1..=32 uniquely named surfaces of unique kinds with a CSS selector, and
    /// gestures only on a target that also captures. The read-only tier never performs gestures.
    /// A gesture sends real pointer and touch input, so it needs a headless browser nobody else types into.
    fn into_surfaces(
        self,
        visual_enabled: bool,
        headless: bool,
        read_only: bool,
    ) -> Result<Option<Vec<GestureSurface>>, &'static str> {
        let invalid = "invalid compatibility browser gesture surfaces";
        let mut ids = BTreeSet::new();
        let mut surfaces = Vec::with_capacity(self.surfaces.len());
        if !(1..=32).contains(&self.surfaces.len()) {
            return Err(invalid);
        }
        for surface in self.surfaces {
            let kinds: BTreeSet<_> = surface.kinds.iter().map(|kind| *kind as u8).collect();
            if !super::bounded_string(&surface.id, 100)
                || !ids.insert(surface.id.clone())
                || !(1..=2).contains(&surface.kinds.len())
                || kinds.len() != surface.kinds.len()
                || surface.selector.is_empty()
                || surface.selector.encode_utf16().count() > 512
                || !adl_chromium_driver::valid_gesture_selector(&surface.selector)
            {
                return Err(invalid);
            }
            surfaces.push(GestureSurface {
                id: surface.id,
                selector: surface.selector,
                kinds: surface
                    .kinds
                    .iter()
                    .map(|kind| match kind {
                        CompatibilityGestureKind::Drag => GestureKind::Drag,
                        CompatibilityGestureKind::Swipe => GestureKind::Swipe,
                    })
                    .collect(),
            });
        }
        if !self.enabled {
            return Ok(None);
        }
        if !visual_enabled {
            return Err("compatibility gestures require visual capture on the same target");
        }
        if !headless {
            return Err(
                "compatibility gestures send real input and require a headless browser (browserHeadless must not be false)",
            );
        }
        Ok((!read_only).then_some(surfaces))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompatibilityBrowserVisual {
    enabled: bool,
    #[serde(default)]
    mask_selectors: Vec<String>,
}

fn non_null<'de, D, T>(input: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(input).map(Some)
}

impl CompatibilityBrowserVisual {
    fn into_masks(self) -> Result<Option<Vec<String>>, &'static str> {
        if self.mask_selectors.len() > 64
            || !self
                .mask_selectors
                .iter()
                .all(|selector| adl_chromium_driver::valid_mask_selector(selector))
        {
            return Err("invalid compatibility browser mask selectors");
        }
        Ok(self.enabled.then_some(self.mask_selectors))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CompatibilityControl {
    selector: String,
    actions: Vec<String>,
}

fn controls(
    entries: Option<Vec<CompatibilityControl>>,
    restrict: bool,
    can_use_guarded_input: bool,
) -> Result<Option<Vec<SelectorRule>>, &'static str> {
    let entries = entries.unwrap_or_default();
    let invalid = "invalid compatibility browser control rule";
    if entries.len() > 64 {
        return Err(invalid);
    }
    let mut rules = Vec::new();
    for entry in entries {
        if entry.selector.is_empty()
            || entry.selector.encode_utf16().count() > 512
            || entry.selector.contains('\0')
            || !(1..=11).contains(&entry.actions.len())
        {
            return Err(invalid);
        }
        let mut actions = Vec::new();
        for action in entry.actions {
            actions.push(match action.as_str() {
                "click" => SelectorAction::Click,
                "fill" => SelectorAction::Fill,
                "check" => SelectorAction::Check,
                "select" => SelectorAction::Select,
                "scroll" | "navigate" | "read_state" | "wait_for" | "back" => continue,
                "hover" | "press" if !restrict => continue,
                "hover" if can_use_guarded_input => SelectorAction::Hover,
                "press" if can_use_guarded_input => SelectorAction::Press,
                "hover" | "press" => {
                    return Err("compatibility selector-based hover and key input require a headless numeric loopback HTTP target");
                }
                _ => return Err(invalid),
            });
        }
        if !actions.is_empty() {
            rules.push(SelectorRule {
                selector: entry.selector,
                actions,
            });
        }
    }
    Ok(restrict.then_some(rules))
}

fn present_audit_path<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

fn present_controls<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Vec<CompatibilityControl>>, D::Error> {
    Vec::deserialize(input).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompatibilityDesktop {
    helper_path: Option<PathBuf>,
    app_id: String,
    app_path: PathBuf,
    classification: Classification,
    #[serde(default)]
    allow_all_applications: bool,
    #[serde(default)]
    allow_all_operations: bool,
    #[serde(default, rename = "restrictTargets")]
    _restrict_targets: bool,
    controls_path: Option<PathBuf>,
    #[serde(default, deserialize_with = "non_null")]
    visual: Option<CompatibilityDesktopVisual>,
    #[serde(default, deserialize_with = "non_null")]
    interactive: Option<InputPolicy>,
    #[serde(default, deserialize_with = "non_null")]
    lifecycle: Option<Lifecycle>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CompatibilityDesktopVisual {
    enabled: bool,
    #[serde(default)]
    allow_unredacted: bool,
    #[serde(default)]
    mask_regions: Vec<Crop>,
}

impl CompatibilityDesktopVisual {
    fn into_native(self) -> VisualPermission {
        VisualPermission::new(self.enabled, self.allow_unredacted, self.mask_regions)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Classification {
    Public,
    Internal,
}

impl CompatibilityDesktop {
    fn validate(&self) -> Result<(), &'static str> {
        if !matches!(self.classification, Classification::Public) {
            return Err(
                "compatibility desktop policies with additional grants or controls require an explicit native configuration",
            );
        }
        if self.app_id.trim().is_empty()
            || self.app_id.encode_utf16().count() > 128
            || self.app_id.chars().any(char::is_control)
            || !self.app_path.is_absolute()
            || self
                .helper_path
                .as_ref()
                .is_some_and(|path| !path.is_absolute())
            || self.controls_path.as_ref().is_some_and(|path| {
                !path.is_absolute() || path.as_os_str().to_string_lossy().contains('\0')
            })
        {
            return Err(
                "compatibility desktop settings require a bounded application ID and absolute paths",
            );
        }
        Ok(())
    }

    fn into_native(self, mode: Option<OperationMode>) -> Result<NativeDesktop, &'static str> {
        let helper = self
            .helper_path
            .or_else(|| env::var_os("ADL_BUNDLED_HELPER_PATH").map(PathBuf::from))
            .filter(|path| path.is_absolute())
            .ok_or("compatibility desktop settings require an absolute helperPath")?;
        let read_only = matches!(mode, Some(OperationMode::ReadOnly));
        // `allowAllOperations` replaces the control allowlist and the tier:
        // the helper accepts neither next to it.
        let controls_path = self
            .controls_path
            .filter(|_| !read_only && !self.allow_all_operations);
        let interactive = self.interactive.unwrap_or_default();
        let visual = self
            .visual
            .map(CompatibilityDesktopVisual::into_native)
            .unwrap_or_default();
        let operation_mode =
            if controls_path.is_some() || matches!(mode, Some(OperationMode::Standard)) {
                OperationMode::Standard
            } else {
                OperationMode::ReadOnly
            };
        Ok(NativeDesktop {
            helper,
            application_id: self.app_id,
            application_path: self.app_path,
            operation_mode,
            lifecycle: self.lifecycle,
            visual,
            controls_path,
            interactive,
            all_operations: self.allow_all_operations,
            all_applications: self.allow_all_applications,
        })
    }
}

pub(super) struct Parsed {
    pub native: NativeConfig,
    pub limits: Limits,
    pub targets: Vec<CompatibilityBrowserTarget>,
    pub audit_path: Option<PathBuf>,
    pub deadlines: crate::compat_deadline::Limits,
}

pub(super) fn parse(bytes: &[u8]) -> Result<Parsed, &'static str> {
    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err("invalid compatibility configuration");
    }
    let legacy: CompatibilityConfig =
        serde_json::from_slice(bytes).map_err(|_| "invalid compatibility configuration")?;
    if legacy.browser_targets.len() > 64 {
        return Err("too many compatibility browser targets");
    }
    let audit_path = legacy
        .audit_path
        .map(|path| {
            if path.is_empty() || path.encode_utf16().count() > 4_096 || path.contains('\0') {
                return Err("invalid compatibility auditPath");
            }
            Ok(PathBuf::from(path))
        })
        .transpose()?;
    let timeout = |value: Option<usize>| {
        value
            .map(|ms| {
                (100..=120_000)
                    .contains(&ms)
                    .then(|| Duration::from_millis(ms as u64))
                    .ok_or("compatibility timeouts must be between 100 and 120000 ms")
            })
            .transpose()
    };
    let deadlines = crate::compat_deadline::Limits {
        startup: timeout(legacy.startup_timeout_ms)?,
        action: timeout(legacy.action_timeout_ms)?,
    };
    let token_budget = legacy.default_token_budget.unwrap_or(DEFAULT_TOKEN_BUDGET);
    if !(256..=8_000).contains(&token_budget) {
        return Err("compatibility defaultTokenBudget must be between 256 and 8000");
    }
    let defaults = Limits::default();
    let limits = Limits {
        max_sessions: legacy.max_sessions.unwrap_or(defaults.max_sessions),
        max_batch_steps: legacy.max_batch_steps.unwrap_or(defaults.max_batch_steps),
        default_observation_budget: token_budget * 4,
        max_observation_elements: legacy.max_elements.unwrap_or(500),
    };
    if !(1..=32).contains(&limits.max_sessions)
        || !(1..=defaults.max_batch_steps).contains(&limits.max_batch_steps)
        || !(1..=1_000).contains(&limits.max_observation_elements)
    {
        return Err("invalid compatibility resource limits");
    }
    // `allowAllOperations` outranks the tier and the per-target control
    // allowlists, exactly as in the policy file's original reader.
    let all_operations = legacy.allow_all_operations;
    // Without `restrictTargets`, the blanket operation grant also reached any
    // origin; `allowAllBrowserOrigins` grants that reach by itself.
    let all_origins =
        legacy.allow_all_browser_origins || (all_operations && !legacy.restrict_targets);
    let selector_mode = legacy.operation_mode.is_none() && !all_operations;
    let gesture_read_only =
        !all_operations && matches!(legacy.operation_mode, Some(OperationMode::ReadOnly));
    let standard = match legacy.operation_mode {
        _ if all_operations => true,
        Some(OperationMode::Ask) => {
            return Err("compatibility approval mode requires an explicit native approval host");
        }
        Some(OperationMode::Standard) => true,
        Some(OperationMode::ReadOnly) | None => false,
    };
    for desktop in [&legacy.windows, &legacy.macos, &legacy.linux]
        .into_iter()
        .flatten()
    {
        desktop.validate()?;
    }
    let desktop = match env::consts::OS {
        "windows" => legacy.windows,
        "macos" => legacy.macos,
        "linux" => legacy.linux,
        _ => None,
    };
    let desktop = desktop
        .map(|desktop| desktop.into_native(legacy.operation_mode))
        .transpose()?;
    let mut aliases = BTreeSet::new();
    let mut targets = Vec::with_capacity(legacy.browser_targets.len());
    for target in legacy.browser_targets {
        if !matches!(target.classification, Classification::Public) {
            return Err(
                "compatibility browser visual permissions and classification require an explicit native configuration",
            );
        }
        if !super::bounded_string(&target.id, 128)
            || !super::bounded_string(&target.label, 200)
            || desktop
                .as_ref()
                .is_some_and(|app| app.application_id == target.id)
            || !aliases.insert(target.id.clone())
        {
            return Err("compatibility browser targets require unique IDs and bounded names");
        }
        let url = browser_url(&target.url).ok_or("invalid compatibility browser target URL")?;
        let visual_enabled = target.visual.as_ref().is_some_and(|visual| visual.enabled);
        let gestures = target
            .gestures
            .map(|gestures| {
                gestures.into_surfaces(
                    visual_enabled,
                    legacy.browser_headless != Some(false),
                    gesture_read_only,
                )
            })
            .transpose()?
            .flatten();
        let can_use_guarded_input = legacy.allow_loopback
            && legacy.browser_headless != Some(false)
            && super::loopback_url(&target.url).is_some();
        targets.push(CompatibilityBrowserTarget {
            alias: target.id,
            label: target.label,
            url,
            selector_controls: controls(target.controls, selector_mode, can_use_guarded_input)?,
            visual_masks: target
                .visual
                .map(CompatibilityBrowserVisual::into_masks)
                .transpose()?
                .flatten(),
            gestures,
        });
    }
    Ok(Parsed {
        native: NativeConfig {
            browser_origins: legacy.allowed_origins,
            browser_resource_origins: legacy.resource_origins,
            consequential_allow_labels: legacy.consequential_allow_labels,
            consequential_deny_labels: legacy.consequential_deny_labels,
            allow_loopback: legacy.allow_loopback,
            browser_javascript: true,
            browser_headless: legacy.browser_headless,
            browser_proxy_server: legacy.browser_proxy_server,
            browser_proxy_connect_by_hostname: legacy.browser_proxy_connect_by_hostname,
            allow_browser_dom_actions: standard
                || targets.iter().any(|target| {
                    target
                        .selector_controls
                        .as_ref()
                        .is_some_and(|rules| !rules.is_empty())
                }),
            session_ttl_ms: legacy.session_ttl_ms,
            desktop,
            allow_all_browser_origins: all_origins,
            allow_private_network: legacy.allow_private_network,
            allow_personal_data: legacy.allow_personal_data,
            allow_all_operations: all_operations,
            ..NativeConfig::default()
        },
        limits,
        targets,
        audit_path,
        deadlines,
    })
}

#[cfg(test)]
mod tests {
    use super::{Parsed, parse};
    use crate::config::Config;
    use serde_json::json;
    use std::ffi::OsString;

    #[test]
    fn translates_origins_and_preserves_read_only_defaults() {
        let settings = json!({
            "allowedOrigins": ["https://example.com"],
            "resourceOrigins": ["https://static.example.com"],
            "browserTargets": [],
            "browserHeadless": false,
            "sessionTtlMs": 60_000,
        });
        let Parsed {
            native,
            limits,
            targets,
            ..
        } = parse(&serde_json::to_vec(&settings).unwrap()).unwrap();
        assert_eq!(native.browser_origins, ["https://example.com"]);
        assert_eq!(
            native.browser_resource_origins,
            ["https://static.example.com"]
        );
        assert_eq!(native.browser_headless, Some(false));
        assert_eq!(native.session_ttl_ms, Some(60_000));
        assert_eq!(limits.default_observation_budget, 7_200);
        assert!(targets.is_empty());
        assert!(native.browser_javascript);
        assert!(!native.allow_browser_dom_actions);
        assert!(!native.allow_form_submission);
    }

    #[test]
    fn standard_allows_bounded_dom_actions_without_form_submission() {
        let Parsed {
            native,
            limits,
            ..
        } = parse(
            br#"{
            "operationMode":"standard",
            "allowLoopback":true,
            "allowedOrigins":["http://127.0.0.1:4000"],
                "defaultTokenBudget":256,
                "restrictTargets":true,
                "maxSessions":2,
                "maxBatchSteps":1,
                "maxElements":10
        }"#,
        )
        .unwrap();
        assert!(native.allow_loopback);
        assert!(native.allow_browser_dom_actions);
        assert!(!native.allow_browser_trusted_click);
        assert!(!native.allow_browser_html5_drag);
        assert!(!native.allow_form_submission);
        assert_eq!(limits.default_observation_budget, 1_024);
        assert_eq!(limits.max_sessions, 2);
        assert_eq!(limits.max_batch_steps, 1);
        assert_eq!(limits.max_observation_elements, 10);
    }

    fn gesture_settings(extra: serde_json::Value, target: serde_json::Value) -> Vec<u8> {
        let mut settings = json!({
            "allowedOrigins":["https://example.com"],
            "browserTargets":[{
                "id":"board", "label":"Board", "classification":"PUBLIC",
                "url":"https://example.com/board",
                "visual":{"enabled":true},
                "gestures":{"enabled":true,"surfaces":[
                    {"id":"board","selector":"#board","kinds":["drag","swipe"]},
                    {"id":"slider","selector":"css=.slider","kinds":["drag"]}]}
            }]
        });
        for (key, value) in extra.as_object().unwrap() {
            settings[key] = value.clone();
        }
        for (key, value) in target.as_object().unwrap() {
            settings["browserTargets"][0][key] = value.clone();
        }
        serde_json::to_vec(&settings).unwrap()
    }

    #[test]
    fn legacy_gestures_keep_their_surfaces_unless_the_tier_or_browser_forbids_them() {
        use adl_chromium_driver::GestureKind;
        let parsed = parse(&gesture_settings(json!({}), json!({}))).unwrap();
        let surfaces = parsed.targets[0].gestures.as_deref().unwrap();
        assert_eq!(surfaces.len(), 2);
        assert_eq!(surfaces[0].id, "board");
        assert_eq!(surfaces[0].kinds, [GestureKind::Drag, GestureKind::Swipe]);
        assert_eq!(surfaces[1].css(), ".slider");
        // Standard and unset modes may gesture; read-only never does.
        let parsed = parse(&gesture_settings(json!({"operationMode":"standard"}), json!({}))).unwrap();
        assert!(parsed.targets[0].gestures.is_some());
        let parsed = parse(&gesture_settings(json!({"operationMode":"read_only"}), json!({}))).unwrap();
        assert!(parsed.targets[0].gestures.is_none());
        // A disabled block is valid but grants nothing.
        let parsed = parse(&gesture_settings(
            json!({}),
            json!({"gestures":{"enabled":false,"surfaces":[{"id":"a","selector":"#a","kinds":["drag"]}]}}),
        ))
        .unwrap();
        assert!(parsed.targets[0].gestures.is_none());
    }

    #[test]
    fn legacy_gestures_need_capture_a_headless_browser_and_well_formed_surfaces() {
        let surface = |id: &str, selector: &str, kinds: serde_json::Value| {
            json!({"enabled":true,"surfaces":[{"id":id,"selector":selector,"kinds":kinds}]})
        };
        for settings in [
            // No visual capture on the same target.
            gesture_settings(json!({}), json!({"visual":{"enabled":false}})),
            // Real input into a visible browser a person may be typing in.
            gesture_settings(json!({"browserHeadless":false}), json!({})),
            // Unique ids, kinds, a real CSS selector and bounded counts.
            gesture_settings(json!({}), json!({"gestures":{"enabled":true,"surfaces":[]}})),
            gesture_settings(json!({}), json!({"gestures":surface("a", "", json!(["drag"]))})),
            gesture_settings(json!({}), json!({"gestures":surface("a", "text=Board", json!(["drag"]))})),
            gesture_settings(json!({}), json!({"gestures":surface("a", "#a:hover", json!(["drag"]))})),
            gesture_settings(json!({}), json!({"gestures":surface("a", "#a", json!([]))})),
            gesture_settings(json!({}), json!({"gestures":surface("a", "#a", json!(["drag", "drag"]))})),
            gesture_settings(json!({}), json!({"gestures":surface("a", "#a", json!(["scroll"]))})),
            gesture_settings(json!({}), json!({"gestures":{"enabled":true,"surfaces":[
                {"id":"a","selector":"#a","kinds":["drag"]},{"id":"a","selector":"#b","kinds":["drag"]}]}})),
            gesture_settings(json!({}), json!({"gestures":{"enabled":true,"surfaces":[
                {"id":"a","selector":"#a","kinds":["drag"],"extra":true}]}})),
            gesture_settings(json!({}), json!({"gestures":null})),
        ] {
            assert!(parse(&settings).is_err(), "{}", String::from_utf8_lossy(&settings));
        }
        // The blanket operation grant keeps the configured surfaces; it lifts no
        // requirement of the gesture path (capture, headless browser, surfaces).
        let broad = parse(&gesture_settings(json!({"allowAllOperations":true}), json!({}))).unwrap();
        assert!(broad.targets[0].gestures.is_some());
        let broad_read_only = parse(&gesture_settings(
            json!({"allowAllOperations":true,"operationMode":"read_only"}),
            json!({}),
        ))
        .unwrap();
        assert!(broad_read_only.targets[0].gestures.is_some());
        assert!(parse(&gesture_settings(
            json!({"allowAllOperations":true,"browserHeadless":false}),
            json!({})
        ))
        .is_err());
        let many: Vec<_> = (0..33)
            .map(|index| json!({"id":format!("s{index}"),"selector":"#a","kinds":["drag"]}))
            .collect();
        assert!(parse(&gesture_settings(json!({}), json!({"gestures":{"enabled":true,"surfaces":many}}))).is_err());
    }

    #[test]
    fn retains_the_configured_browser_alias_and_entry_path() {
        let parsed = parse(
            br#"{
            "allowedOrigins":["https://example.com"],
            "browserTargets":[{
                "id":"docs",
                "label":"Documentation",
                "url":"https://example.com/docs/start",
                "classification":"PUBLIC"
            }]
        }"#,
        )
        .unwrap();
        assert_eq!(parsed.targets[0].alias, "docs");
        assert_eq!(parsed.targets[0].label, "Documentation");
        assert_eq!(parsed.targets[0].url.path(), "/docs/start");
    }

    #[test]
    fn legacy_config_flag_preserves_target_scoped_visual_settings() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let args = [
            OsString::from("--config"),
            file.path().as_os_str().to_owned(),
        ];
        let settings = json!({
            "allowedOrigins":["https://example.com"],
            "browserTargets":[{
                "id":"capture", "label":"Capture", "classification":"PUBLIC",
                "url":"https://example.com/one", "visual":{"enabled":true,"maskSelectors":["[data-private]"]}
            },{
                "id":"read", "label":"Read", "classification":"PUBLIC",
                "url":"https://example.com/two", "visual":{"enabled":false}
            }]
        });
        std::fs::write(file.path(), settings.to_string()).unwrap();
        let config = Config::load(&args).unwrap();
        let targets = config.compatibility_browser_targets.unwrap();
        assert_eq!(
            targets[0].visual_masks.as_deref(),
            Some(&["[data-private]".to_owned()][..])
        );
        assert!(targets[1].visual_masks.is_none());
        assert!(config.visual_origins.is_empty());
        let mut invalid = settings;
        invalid["browserVisualOrigins"] = json!(["https://example.com"]);
        std::fs::write(file.path(), invalid.to_string()).unwrap();
        assert!(Config::load(&args).is_err());
        std::fs::write(file.path(), br#"{"allowedOrigins":[],"allowedOrigins":[]}"#).unwrap();
        assert!(Config::load(&args).is_err());
    }

    #[test]
    fn legacy_hover_and_press_require_headless_http_loopback_and_an_explicit_rule() {
        let mut settings = json!({
            "allowLoopback":true, "allowedOrigins":["http://127.0.0.1:4173"],
            "browserTargets":[{"id":"sample", "label":"Sample", "classification":"PUBLIC",
                "url":"http://127.0.0.1:4173/index", "controls":[{"selector":"#query","actions":["hover","press"]}]}]
        });
        let read = |value: &serde_json::Value| parse(&serde_json::to_vec(value).unwrap());
        let parsed = read(&settings).unwrap();
        assert!(parsed.native.allow_browser_dom_actions);
        assert!(!parsed.native.allow_browser_trusted_click);
        assert_eq!(
            parsed.targets[0].selector_controls.as_ref().unwrap()[0].actions,
            [super::SelectorAction::Hover, super::SelectorAction::Press]
        );
        settings["browserHeadless"] = json!(false);
        assert!(read(&settings).is_err());
        settings["browserHeadless"] = json!(true);
        settings["browserTargets"][0]["url"] = json!("http://127.1:4173/index");
        assert!(read(&settings).is_err());
        settings["browserTargets"][0]["url"] = json!("https://example.com/index");
        assert!(read(&settings).is_err());
    }

    #[test]
    fn configured_allowlist_is_not_a_browser_grant_without_a_target() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let args = [
            OsString::from("--compat-config"),
            file.path().as_os_str().to_owned(),
        ];
        std::fs::write(
            file.path(),
            br#"{"allowedOrigins":["https://example.com"]}"#,
        )
        .unwrap();
        let config = Config::load(&args).unwrap();
        assert!(config.allowed_url("https://example.com/").is_none());
        assert_eq!(config.limits.default_observation_budget, 7_200);

        std::fs::write(
            file.path(),
            br#"{
                "allowedOrigins":["https://example.com","https://outside.example.com"],
                "browserTargets":[{
                    "id":"docs",
                    "label":"Documentation",
                    "url":"https://example.com/docs/start",
                    "classification":"PUBLIC"
                }]
            }"#,
        )
        .unwrap();
        let config = Config::load(&args).unwrap();
        assert!(
            config
                .allowed_url("https://example.com/docs/page")
                .is_some()
        );
        assert!(config.allowed_url("https://outside.example.com/").is_none());

        std::fs::write(
            file.path(),
            br#"{
                "allowedOrigins":["https://example.com"],
                "browserTargets":[{
                    "id":"docs",
                    "label":"Documentation",
                    "url":"https://outside.example.com",
                    "classification":"PUBLIC"
                }]
            }"#,
        )
        .unwrap();
        assert!(Config::load(&args).is_err());
    }

    #[test]
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    fn desktop_control_path_preserves_the_allowlist_without_broadening_read_only() {
        let cwd = std::env::current_dir().unwrap();
        let path = cwd.join("controls.json");
        let os = std::env::consts::OS;
        let mut settings = json!({(os):{
            "helperPath":cwd.join("helper"), "appPath":cwd.join("app"),
            "appId":"fixture", "classification":"PUBLIC", "controlsPath":path
        }});
        let read = |value: &serde_json::Value| {
            parse(&serde_json::to_vec(value).unwrap()).map(|parsed| parsed.native.desktop.unwrap())
        };
        let allowed = read(&settings).unwrap();
        assert_eq!(allowed.controls_path.as_deref(), Some(path.as_path()));
        assert!(matches!(
            allowed.operation_mode,
            super::OperationMode::Standard
        ));
        settings["operationMode"] = json!("read_only");
        let denied = read(&settings).unwrap();
        assert!(denied.controls_path.is_none());
        assert!(matches!(
            denied.operation_mode,
            super::OperationMode::ReadOnly
        ));
        settings[os]["controlsPath"] = json!("relative.json");
        assert!(read(&settings).is_err());
    }

    #[test]
    fn rejects_unknown_or_unrepresentable_policy() {
        for invalid in [
            json!([]),
            json!({"browserTargets":[{"url":"https://example.com/only-path"}]}),
            json!({"browserTargets":[{"id":"docs","label":"Docs","url":"https://example.com","classification":"PUBLIC","controls":[{"selector":"x","actions":[]}]}]}),
            json!({"browserTargets":[{"id":"docs","label":"Docs","url":"https://example.com","classification":"PUBLIC","controls":null}]}),
            json!({"browserTargets":[{"id":"docs","label":"Docs","url":"https://example.com","classification":"PUBLIC","visual":null}]}),
            json!({"operationMode":"ask"}),
            json!({"allowAllOperations":"true"}),
            json!({"allowAllBrowserOrigins":1}),
            json!({"allowPrivateNetwork":null}),
            json!({"allowPersonalData":"yes"}),
            json!({"restrictTargets":"no"}),
            json!({"auditPath":""}),
            json!({"auditPath":false}),
            json!({"auditPath":null}),
            json!({"maxSessions":33}),
            json!({"maxBatchSteps":0}),
            json!({"maxElements":1001}),
            json!({"startupTimeoutMs":99}),
            json!({"actionTimeoutMs":120_001}),
            json!({"defaultTokenBudget":255}),
            json!({"browserOrigins":["https://example.com"]}),
            json!({"allowLoopback":"false"}),
        ] {
            assert!(
                parse(&serde_json::to_vec(&invalid).unwrap()).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn rejects_duplicate_authorization_properties() {
        assert!(parse(br#"{"allowLoopback":true,"allowLoopback":false}"#).is_err());
    }

    fn load(settings: &serde_json::Value) -> Result<Config, &'static str> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), settings.to_string()).unwrap();
        Config::load(&[
            OsString::from("--compat-config"),
            file.path().as_os_str().to_owned(),
        ])
    }

    // tests/policy.test.ts: "policy is closed by default"; the broad grants of
    // the policy file keep the meaning its original reader gave them
    // (resolveAllowedAddresses, openGranted and extensionPolicy).
    #[test]
    fn broad_grants_keep_the_meaning_of_the_original_policy_file() {
        let closed = load(&json!({})).unwrap();
        assert!(!closed.all_browser_origins && !closed.all_operations);
        assert!(closed.allowed_url("https://example.com/").is_none());

        let reach = load(&json!({"allowAllBrowserOrigins":true,"allowLoopback":true,
            "allowPrivateNetwork":true,"allowPersonalData":true}))
        .unwrap();
        assert!(reach.all_browser_origins && reach.any_origin_capture);
        assert!(reach.allow_private_network && reach.allow_personal_data);
        assert!(!reach.all_operations && !reach.forms && !reach.browser_dom_actions);
        for url in [
            "https://example.com/docs",
            "http://127.0.0.1:32145/path",
            "http://192.168.1.2/path",
        ] {
            assert!(reach.allowed_url(url).is_some(), "{url}");
        }
        assert!(reach.allowed_url("http://169.254.169.254/").is_none());
        let public_only = load(&json!({"allowAllBrowserOrigins":true})).unwrap();
        assert!(public_only.allowed_url("https://example.com/").is_some());
        assert!(public_only.allowed_url("http://127.0.0.1:32145/").is_none());
        assert!(public_only.allowed_url("http://192.168.1.2/").is_none());

        // The blanket operation grant also reached every origin unless
        // restrictTargets kept the origin checks in force.
        let blanket = load(&json!({"allowAllOperations":true})).unwrap();
        assert!(blanket.all_operations && blanket.all_browser_origins);
        assert!(blanket.forms && blanket.browser_dom_actions);
        assert!(blanket.action_labels.unrestricted);
        assert!(blanket.allowed_url("https://example.com/").is_some());
        let restricted = load(&json!({
            "allowAllOperations":true, "restrictTargets":true, "operationMode":"read_only",
            "allowedOrigins":["https://example.com"],
            "browserTargets":[{"id":"docs","label":"Docs","classification":"PUBLIC",
                "url":"https://example.com/docs",
                "controls":[{"selector":"#only","actions":["click"]}]}]
        }))
        .unwrap();
        assert!(restricted.all_operations && !restricted.all_browser_origins);
        assert!(restricted.forms && restricted.browser_dom_actions);
        assert!(restricted.allowed_url("https://example.com/next").is_some());
        assert!(restricted.allowed_url("https://outside.example.com/").is_none());
        // The grant replaces the per-target control allowlist.
        assert!(
            restricted.compatibility_browser_targets.unwrap()[0]
                .selector_controls
                .is_none()
        );
        // A target outside allowedOrigins needs the origin grant.
        let outside = json!({
            "allowedOrigins":["https://example.com"],
            "browserTargets":[{"id":"docs","label":"Docs","classification":"PUBLIC",
                "url":"https://outside.example.com"}]
        });
        assert!(load(&outside).is_err());
        let mut granted = outside;
        granted["allowAllBrowserOrigins"] = json!(true);
        assert!(load(&granted).is_ok());
        // Loopback keeps its own switch and literal spelling under the grant.
        granted["browserTargets"][0]["url"] = json!("http://127.0.0.1:4173/");
        assert!(load(&granted).is_err());
        granted["allowLoopback"] = json!(true);
        assert!(load(&granted).is_ok());
        granted["browserTargets"][0]["url"] = json!("http://localhost:4173/");
        assert!(load(&granted).is_err());
    }

    #[test]
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    fn desktop_broad_grants_select_every_application_and_operation() {
        use crate::desktop::DesktopMode;
        let cwd = std::env::current_dir().unwrap();
        let os = std::env::consts::OS;
        let mut settings = json!({(os):{
            "helperPath":cwd.join("helper"), "appPath":cwd.join("helper"),
            "appId":"*", "classification":"PUBLIC",
            "allowAllApplications":true, "allowAllOperations":true,
            "controlsPath":cwd.join("controls.json")
        }});
        let desktop = load(&settings).unwrap().desktop.unwrap();
        assert!(desktop.all_applications);
        assert!(desktop.operation_mode == DesktopMode::All);
        assert!(desktop.controls_path.is_none());
        settings[os]["allowAllOperations"] = json!(false);
        settings[os]["allowAllApplications"] = json!(false);
        settings[os]["appId"] = json!("fixture");
        let desktop = load(&settings).unwrap().desktop.unwrap();
        assert!(!desktop.all_applications);
        assert!(desktop.operation_mode == DesktopMode::Standard);
        assert!(desktop.controls_path.is_some());
    }
}
