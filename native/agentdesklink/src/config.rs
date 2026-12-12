use crate::{
    approval::Broker,
    desktop::{DesktopConfig, DesktopMode, input::InputPolicy},
    desktop_visual::VisualPermission,
    operation_host::{self, is_epoch},
};
use adl_chromium_driver::{BrowserLaunchMode, BrowserProxy, private_address, public_address};
use adl_engine_core::action_classifier::LabelLists;
use adl_extension_core::read_config_descriptor;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read,
    net::IpAddr,
    ops::Deref,
    path::{Path, PathBuf},
    time::Duration,
};
use url::{Host, Url};

mod compat;

pub use crate::browser_host::discover_chromium;

const CONFIG_BYTES: usize = 65_536;
const MAX_ORIGINS: usize = 64;
const MAX_URL_BYTES: usize = 2048;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
struct NativeConfig {
    browser_origins: Vec<String>,
    browser_resource_origins: Vec<String>,
    browser_visual_origins: Vec<String>,
    browser_mask_selectors: Vec<BrowserMaskSelectors>,
    consequential_allow_labels: Vec<String>,
    consequential_deny_labels: Vec<String>,
    allow_loopback: bool,
    #[serde(rename = "browserJavaScript")]
    browser_javascript: bool,
    browser_headless: Option<bool>,
    browser_proxy_server: Option<String>,
    browser_proxy_connect_by_hostname: bool,
    allow_browser_dom_actions: bool,
    allow_browser_trusted_click: bool,
    allow_browser_html5_drag: bool,
    allow_form_submission: bool,
    browser_executable: Option<PathBuf>,
    session_ttl_ms: Option<u64>,
    desktop: Option<NativeDesktop>,
    // Broad grants. Only the compatibility schema can set them: its field
    // names route a file to that parser before this one is tried.
    #[serde(skip)]
    allow_all_browser_origins: bool,
    #[serde(skip)]
    allow_private_network: bool,
    #[serde(skip)]
    allow_personal_data: bool,
    #[serde(skip)]
    allow_all_operations: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BrowserMaskSelectors {
    origin: String,
    selectors: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NativeDesktop {
    helper: PathBuf,
    application_id: String,
    application_path: PathBuf,
    #[serde(default)]
    operation_mode: OperationMode,
    lifecycle: Option<Lifecycle>,
    #[serde(default)]
    visual: VisualPermission,
    controls_path: Option<PathBuf>,
    #[serde(default)]
    interactive: InputPolicy,
    #[serde(skip)]
    all_operations: bool,
    #[serde(skip)]
    all_applications: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lifecycle {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RuntimeSettings {
    session_ttl_ms: Option<u64>,
    browser_headless: Option<bool>,
    browser_proxy_server: Option<String>,
    browser_proxy_connect_by_hostname: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
struct Permissions {
    browser_origins: Vec<String>,
    allow_loopback: bool,
    browser_resource_origins: Vec<String>,
    allow_personal_data: bool,
    desktop_app_id: String,
    desktop_app_path: String,
    allow_all_operations: bool,
    operation_mode: OperationMode,
    allow_physical_input: bool,
    allow_unredacted_images: bool,
    allow_private_network: bool,
    allow_all_browser_origins: bool,
    allow_all_applications: bool,
    consequential_allow_labels: Vec<String>,
    consequential_deny_labels: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum OperationMode {
    #[default]
    ReadOnly,
    Standard,
    Ask,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Descriptor {
    schema_version: u8,
    owner: String,
    generation: String,
    enabled: bool,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
}

#[derive(Default)]
pub struct Control {
    descriptor: Option<(PathBuf, Vec<u8>)>,
    operation: Option<(PathBuf, String)>,
}

impl Control {
    pub fn allowed(&self) -> bool {
        self.descriptor.as_ref().is_none_or(|(path, original)| {
            read_config_descriptor(path)
                .is_ok_and(|value| value.is_some_and(|(raw, _)| raw == *original))
        }) && self.operation.as_ref().is_none_or(|(path, epoch)| {
            operation_host::read(path)
                .ok()
                .flatten()
                .is_some_and(|state| !state.stopped && state.epoch == *epoch)
        })
    }
}

/// The consequential-label lists, and whether the trusted grant of all
/// operations lifts the consequential gate they feed.
pub struct ActionLabels {
    pub lists: LabelLists,
    pub unrestricted: bool,
    /// `allowPersonalData`: names, addresses, phone numbers and the like stay
    /// readable in observations, approvals and typed values. Credentials are
    /// masked regardless.
    pub allow_personal: bool,
}

impl Deref for ActionLabels {
    type Target = LabelLists;

    fn deref(&self) -> &LabelLists {
        &self.lists
    }
}

pub struct Config {
    pub audit: Option<crate::audit::AuditLog>,
    pub compatibility_deadlines: crate::compat_deadline::Limits,
    pub origins: BTreeSet<String>,
    /// Origins a legacy policy file lists in `allowedOrigins` without a browser target. They are
    /// not opened, listed or captured; a navigation of a session may be redirected there and act
    /// under the operation tier (a sign-in that passes through an identity provider).
    pub transit_origins: BTreeSet<String>,
    pub compatibility_browser_targets: Option<Vec<CompatibilityBrowserTarget>>,
    pub resource_origins: BTreeSet<String>,
    pub visual_origins: BTreeSet<String>,
    pub visual_selectors: BTreeMap<String, Vec<String>>,
    pub action_labels: ActionLabels,
    pub allow_loopback: bool,
    /// `allowPrivateNetwork`: RFC 1918, carrier-grade NAT and unique-local
    /// destinations of the granted origins are reachable.
    pub allow_private_network: bool,
    /// `allowAllBrowserOrigins`: any HTTP(S) origin may be opened without
    /// registering it, and a session may navigate to it.
    pub all_browser_origins: bool,
    /// Whether a session on an unregistered origin may capture masked views.
    pub any_origin_capture: bool,
    /// `allowAllOperations`: ordinary and consequential operations and
    /// same-origin writes proceed without a per-action confirmation.
    pub all_operations: bool,
    /// `allowPersonalData`: personal data (addresses, phone numbers and the
    /// like) is left readable. Credentials stay redacted either way.
    pub allow_personal_data: bool,
    pub javascript: bool,
    pub browser_launch_mode: BrowserLaunchMode,
    pub browser_proxy: Option<BrowserProxy>,
    pub browser_dom_actions: bool,
    pub browser_trusted_click: bool,
    /// Hover and the supported keys are ordinary operations of this launch, on every admitted
    /// origin: a managed launch of the standard tier or above with page script and a headless
    /// browser (see `adl_chromium_driver`'s `guarded_input`). A visible browser offers neither,
    /// because a person's input in its window cannot be told from the guarded event.
    pub browser_guarded_input: bool,
    pub browser_html5_drag: bool,
    pub forms: bool,
    pub browser_site_grants: bool,
    pub desktop: Option<DesktopConfig>,
    pub broker: Option<Broker>,
    pub executable: Option<PathBuf>,
    pub control: Control,
    pub cwd: Option<PathBuf>,
    pub ttl: Duration,
    pub limits: Limits,
}

pub struct Limits {
    pub max_sessions: usize,
    pub max_batch_steps: usize,
    pub default_observation_budget: usize,
    pub max_observation_elements: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_sessions: 4,
            max_batch_steps: adl_engine_core::native_tasks::MAX_STEPS,
            default_observation_budget: 16_000,
            max_observation_elements: usize::MAX,
        }
    }
}

pub struct CompatibilityBrowserTarget {
    pub alias: String,
    pub label: String,
    pub url: Url,
    pub selector_controls: Option<Vec<adl_chromium_driver::SelectorRule>>,
    pub visual_masks: Option<Vec<String>>,
    /// Legacy `gestures` surfaces; present only when gestures are enabled and permitted.
    pub gestures: Option<Vec<adl_chromium_driver::GestureSurface>>,
}

impl Config {
    pub fn load(args: &[std::ffi::OsString]) -> Result<Self, &'static str> {
        match args {
            [] => Self::from_env(None),
            [flag, file] if flag == "--config" || flag == "--compat-config" => {
                let file = Path::new(file);
                let raw =
                    read_file(file, CONFIG_BYTES).ok_or("cannot read the native configuration")?;
                let (parsed, compatibility, audit_path) = if flag == "--compat-config" || compat::uses_legacy_fields(&raw) {
                    let compat::Parsed { native, targets, limits, audit_path, deadlines } = compat::parse(&raw)?;
                    (native, Some((targets, limits, deadlines)), audit_path)
                } else {
                    if raw.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
                        return Err("invalid native configuration");
                    }
                    (
                        serde_json::from_slice(&raw).map_err(|_| "invalid native configuration")?,
                        None,
                        None,
                    )
                };
                let mut config = Self::from_env(None)?;
                config.origins = origins(&parsed.browser_origins, parsed.allow_loopback, true)?;
                // A configuration file states every grant itself; none is
                // inherited from the environment.
                config.all_browser_origins = parsed.allow_all_browser_origins;
                config.any_origin_capture = parsed.allow_all_browser_origins;
                config.allow_private_network = parsed.allow_private_network;
                config.allow_personal_data = parsed.allow_personal_data;
                config.all_operations = parsed.allow_all_operations;
                if let Some((targets, limits, deadlines)) = compatibility {
                    let mut granted = BTreeSet::new();
                    for target in &targets {
                        let origin = target.url.origin().ascii_serialization();
                        if !config.all_browser_origins && !config.origins.contains(&origin) {
                            return Err("compatibility browser target is outside allowedOrigins");
                        }
                        if is_loopback(&target.url)
                            && !(parsed.allow_loopback
                                && loopback_url(target.url.as_str()).is_some())
                        {
                            return Err(
                                "native browser origins must be explicit HTTP(S) origins; loopback requires allowLoopback and a literal HTTP address",
                            );
                        }
                        granted.insert(origin);
                    }
                    if !config.all_browser_origins {
                        config.transit_origins =
                            config.origins.difference(&granted).cloned().collect();
                    }
                    config.origins = granted;
                    config.limits = limits;
                    config.compatibility_deadlines = deadlines;
                    config.compatibility_browser_targets = Some(targets);
                }
                config.resource_origins = origins(
                    &parsed.browser_resource_origins,
                    parsed.allow_loopback,
                    true,
                )?;
                config.visual_origins =
                    origins(&parsed.browser_visual_origins, parsed.allow_loopback, true)?;
                if !config.visual_origins.is_subset(&config.origins) {
                    return Err(
                        "visual browser origins must belong to the configured browser origins",
                    );
                }
                config.visual_selectors = visual_selectors(
                    parsed.browser_mask_selectors,
                    &config.visual_origins,
                    parsed.allow_loopback,
                )?;
                if !bounded_labels(
                    &parsed.consequential_allow_labels,
                    &parsed.consequential_deny_labels,
                ) {
                    return Err("invalid native action labels");
                }
                config.action_labels = ActionLabels {
                    lists: LabelLists {
                        allow: parsed.consequential_allow_labels,
                        deny: parsed.consequential_deny_labels,
                    },
                    unrestricted: parsed.allow_all_operations,
                    allow_personal: parsed.allow_personal_data,
                };
                config.allow_loopback = parsed.allow_loopback;
                config.javascript = parsed.browser_javascript;
                config.browser_launch_mode = browser_launch_mode(parsed.browser_headless);
                config.browser_proxy = browser_proxy(
                    parsed.browser_proxy_server.as_deref(),
                    parsed.browser_proxy_connect_by_hostname,
                )?;
                if parsed.allow_browser_dom_actions && !config.javascript {
                    return Err("native DOM actions require browserJavaScript");
                }
                config.browser_dom_actions = parsed.allow_browser_dom_actions;
                // A configuration file grants hover and keys itself (trusted input on a loopback
                // origin, or per selector); nothing is inherited from the environment.
                config.browser_guarded_input = false;
                if parsed.allow_browser_trusted_click
                    && (!config.browser_dom_actions
                        || !config.allow_loopback
                        || !config
                            .origins
                            .iter()
                            .any(|origin| loopback_url(origin).is_some()))
                {
                    return Err(
                        "native trusted click requires DOM actions and an explicit numeric loopback origin",
                    );
                }
                config.browser_trusted_click = parsed.allow_browser_trusted_click;
                if parsed.allow_browser_html5_drag
                    && (!config.browser_dom_actions
                        || !config.allow_loopback
                        || !config
                            .origins
                            .iter()
                            .any(|origin| loopback_url(origin).is_some()))
                {
                    return Err(
                        "native HTML5 drag requires DOM actions and an explicit numeric loopback origin",
                    );
                }
                config.browser_html5_drag = parsed.allow_browser_html5_drag;
                if config.browser_launch_mode == BrowserLaunchMode::Visible
                    && (config.browser_trusted_click || config.browser_html5_drag)
                {
                    return Err("native trusted browser input requires headless mode");
                }
                config.forms = parsed.allow_form_submission || parsed.allow_all_operations;
                if parsed
                    .desktop
                    .as_ref()
                    .is_some_and(|desktop| !desktop.visual.valid())
                {
                    return Err("invalid desktop visual regions");
                }
                if parsed.desktop.as_ref().is_some_and(|desktop| {
                    !desktop.interactive.valid()
                        || desktop.controls_path.as_ref().is_some_and(|path| {
                            !path.is_absolute()
                                || matches!(desktop.operation_mode, OperationMode::Ask)
                        })
                        || (desktop.interactive.enabled
                            && (!cfg!(any(windows, target_os = "macos"))
                                || !desktop.visual.enabled
                                || (cfg!(target_os = "macos") && !desktop.visual.allow_unredacted)
                                || desktop
                                    .lifecycle
                                    .as_ref()
                                    .is_some_and(|lifecycle| lifecycle.enabled)
                                || !(desktop.all_operations
                                    || (desktop.controls_path.is_some()
                                        && matches!(
                                            desktop.operation_mode,
                                            OperationMode::Standard
                                        )))))
                }) {
                    return Err("invalid desktop physical input policy");
                }
                config.desktop = parsed.desktop.map(|desktop| DesktopConfig {
                    helper: desktop.helper,
                    helper_sha256: None,
                    app_id: desktop.application_id,
                    app_path: desktop.application_path,
                    lifecycle_enabled: desktop.lifecycle.is_some_and(|lifecycle| lifecycle.enabled),
                    visual: desktop.visual,
                    controls_path: desktop.controls_path,
                    interactive: desktop.interactive,
                    all_applications: desktop.all_applications,
                    allow_personal: parsed.allow_personal_data,
                    operation_mode: match desktop.operation_mode {
                        _ if desktop.all_operations => DesktopMode::All,
                        OperationMode::Ask if config.broker.is_some() => DesktopMode::Ask,
                        OperationMode::Standard => DesktopMode::Standard,
                        _ => DesktopMode::ReadOnly,
                    },
                });
                if parsed.browser_executable.is_some() {
                    config.executable = executable(parsed.browser_executable)?;
                }
                if let Some(ms) = parsed.session_ttl_ms {
                    config.ttl = ttl(Some(ms))?;
                }
                if let Some(path) = audit_path {
                    let failure = "audit log initialization failed; check auditPath and parent directory permissions";
                    let path = if path.is_absolute() {
                        path
                    } else {
                        let config_path = std::path::absolute(file).map_err(|_| failure)?;
                        config_path.parent().ok_or(failure)?.join(path)
                    };
                    config.audit = Some(crate::audit::AuditLog::open(&path).map_err(|_| failure)?);
                }
                Ok(config)
            }
            [flag, file] if flag == "--managed" => Self::managed(PathBuf::from(file)),
            _ => Err("usage: agentdesklink [--config FILE | --compat-config FILE | --managed ABSOLUTE_FILE]"),
        }
    }

    fn managed(file: PathBuf) -> Result<Self, &'static str> {
        let invalid = "invalid or disabled native launch descriptor";
        if !file.is_absolute() {
            return Err(invalid);
        }
        let (raw, _) = read_config_descriptor(&file)
            .map_err(|_| invalid)?
            .ok_or(invalid)?;
        let descriptor: Descriptor = serde_json::from_slice(&raw).map_err(|_| invalid)?;
        if descriptor.schema_version != 2
            || !descriptor.enabled
            || !bounded_string(&descriptor.owner, 8192)
            || !bounded_string(&descriptor.generation, 256)
            || !descriptor.cwd.is_absolute()
            || !descriptor.cwd.is_dir()
            || descriptor.env.iter().any(|(key, value)| {
                !bounded_string(key, 256) || value.len() > CONFIG_BYTES || value.contains('\0')
            })
        {
            return Err(invalid);
        }
        let mut config = Self::from_env(Some(&descriptor.env))?;
        if config.control.operation.is_none() {
            return Err(invalid);
        }
        config.cwd = Some(descriptor.cwd);
        config.control.descriptor = Some((file, raw));
        Ok(config)
    }

    fn from_env(source: Option<&BTreeMap<String, String>>) -> Result<Self, &'static str> {
        let get =
            |key| source.map_or_else(|| env::var(key).ok(), |values| values.get(key).cloned());
        let grants = get("ADL_MCP_PERMISSIONS");
        let permissions = match grants.as_deref() {
            Some(raw) if raw.len() <= CONFIG_BYTES => serde_json::from_str::<Permissions>(raw)
                .ok()
                .filter(Permissions::bounded)
                .unwrap_or_default(),
            _ => Permissions::default(),
        };
        let browser_origins = origins(
            &permissions.browser_origins,
            permissions.allow_loopback,
            false,
        )?;
        let resource_origins = origins(
            &permissions.browser_resource_origins,
            permissions.allow_loopback,
            false,
        )?;
        let operation_epoch = get("ADL_OPERATION_EPOCH");
        let broker_epoch = get("ADL_APPROVAL_EPOCH");
        let broker = if operation_epoch
            .as_deref()
            .is_none_or(|epoch| broker_epoch.as_deref() == Some(epoch))
        {
            Broker::from_settings(
                get("ADL_APPROVAL_URL"),
                get("ADL_APPROVAL_TOKEN"),
                broker_epoch,
            )
        } else {
            None
        };
        let operation = match (get("ADL_OPERATION_CONTROL"), operation_epoch) {
            (None, None) => None,
            (Some(path), Some(epoch)) if Path::new(&path).is_absolute() && is_epoch(&epoch) => {
                Some((PathBuf::from(path), epoch))
            }
            _ => return Err("invalid operation control settings"),
        };
        // `allowAllOperations` lifts the per-action confirmation, so it is
        // honoured only while the emergency stop of a managed launch can
        // revoke it. It needs no approval host. A direct launch that names an
        // approval host keeps asking for each write, as before.
        let all_operations = operation.is_some() && permissions.allow_all_operations;
        let writes = all_operations
            || (broker.is_some()
                && (permissions.allow_all_operations
                    || matches!(permissions.operation_mode, OperationMode::Ask)));
        // "Ask" without an approval host behaves like the standard tier: the
        // ordinary operations work, while writes and consequential actions
        // stay refused (`approval_unavailable`) because nobody can approve them.
        let managed_standard = operation.is_some()
            && !permissions.allow_all_operations
            && (matches!(permissions.operation_mode, OperationMode::Standard)
                || (matches!(permissions.operation_mode, OperationMode::Ask) && broker.is_none()));
        let desktop_mode = if all_operations {
            DesktopMode::All
        } else if writes && permissions.allow_all_applications {
            // With every application granted, the approval dialog's own host
            // would be a target. Approvals then confirm nothing, so no
            // desktop mutation is offered while they are in use.
            DesktopMode::ReadOnly
        } else if writes {
            DesktopMode::Ask
        } else if managed_standard {
            DesktopMode::Standard
        } else {
            DesktopMode::ReadOnly
        };
        let desktop = match (
            get("ADL_BUNDLED_HELPER_PATH"),
            get("ADL_BUNDLED_HELPER_SHA256"),
        ) {
            (Some(helper), Some(hash))
                if (permissions.allow_all_applications
                    // A wildcard never names one trusted application.
                    || (!permissions.desktop_app_id.is_empty()
                        && permissions.desktop_app_id != "*"
                        && !permissions.desktop_app_path.is_empty()))
                    && hash.len() == 64
                    && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                // `allowAllApplications` names no application: the helper
                // enumerates every window of the current user, and its own
                // absolute path only anchors the required application path.
                let (app_id, app_path) = if permissions.allow_all_applications {
                    ("*".to_owned(), PathBuf::from(&helper))
                } else {
                    (
                        permissions.desktop_app_id,
                        PathBuf::from(permissions.desktop_app_path),
                    )
                };
                let visual = VisualPermission::from_grant(permissions.allow_unredacted_images);
                // `allowPhysicalInput` needs the window image it aims at, a
                // platform with a physical-input helper and a mode that
                // permits ordinary mutations without a per-action approval.
                let interactive = if permissions.allow_physical_input
                    && visual.enabled
                    && cfg!(any(windows, target_os = "macos"))
                    && matches!(desktop_mode, DesktopMode::All | DesktopMode::Standard)
                {
                    InputPolicy::whole_window()
                } else {
                    InputPolicy::default()
                };
                Some(DesktopConfig {
                    helper: PathBuf::from(helper),
                    helper_sha256: Some(hash.to_ascii_lowercase()),
                    app_id,
                    app_path,
                    lifecycle_enabled: false,
                    visual,
                    controls_path: None,
                    interactive,
                    all_applications: permissions.allow_all_applications,
                    allow_personal: permissions.allow_personal_data,
                    operation_mode: desktop_mode,
                })
            }
            _ => None,
        };
        let javascript = get("ADL_NATIVE_BROWSER_JAVASCRIPT").as_deref() == Some("1");
        let managed_browser = javascript && operation.is_some();
        let browser_dom_actions = managed_browser && (writes || managed_standard);
        let browser_site_grants = managed_browser && broker.is_some()
            && matches!(permissions.operation_mode, OperationMode::Ask)
            && !permissions.allow_all_operations;
        // The extension's trusted policy already enables masked captures for its
        // explicitly granted sites. Direct startup keeps visual origins opt-in.
        let visual_origins = if managed_browser {
            browser_origins.clone()
        } else {
            BTreeSet::new()
        };
        let runtime = native_runtime_settings(get("ADL_MCP_RUNTIME_SETTINGS").as_deref())?;
        Ok(Self {
            audit: None,
            compatibility_deadlines: Default::default(),
            origins: browser_origins,
            transit_origins: BTreeSet::new(),
            compatibility_browser_targets: None,
            resource_origins,
            visual_origins,
            visual_selectors: BTreeMap::new(),
            action_labels: ActionLabels {
                lists: LabelLists {
                    allow: permissions.consequential_allow_labels,
                    deny: permissions.consequential_deny_labels,
                },
                unrestricted: all_operations,
                allow_personal: permissions.allow_personal_data,
            },
            allow_loopback: permissions.allow_loopback,
            allow_private_network: permissions.allow_private_network,
            all_browser_origins: permissions.allow_all_browser_origins,
            // As with granted origins, only the extension's trusted launch
            // turns on masked captures.
            any_origin_capture: managed_browser && permissions.allow_all_browser_origins,
            all_operations,
            allow_personal_data: permissions.allow_personal_data,
            javascript,
            browser_launch_mode: runtime.mode,
            browser_proxy: runtime.proxy,
            browser_dom_actions,
            browser_trusted_click: false,
            browser_guarded_input: browser_dom_actions
                && runtime.mode == BrowserLaunchMode::Headless,
            browser_html5_drag: false,
            forms: writes,
            browser_site_grants,
            desktop,
            broker,
            executable: executable(
                get("ADL_BROWSER_EXECUTABLE")
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from),
            )?,
            control: Control {
                descriptor: None,
                operation,
            },
            cwd: None,
            ttl: runtime.ttl,
            limits: Limits::default(),
        })
    }

    /// Whether the origin is granted: registered, or covered by
    /// `allowAllBrowserOrigins`. The network class is checked separately.
    pub fn permits(&self, url: &Url) -> bool {
        self.all_browser_origins
            || self
                .origins
                .contains(url.origin().ascii_serialization().as_str())
    }

    /// Admission of a document URL: a granted origin whose address class the
    /// settings allow. Loopback needs `allowLoopback` and a literal address,
    /// a private-range literal needs `allowPrivateNetwork`, and no grant
    /// reaches link-local (cloud metadata), multicast or reserved addresses.
    /// Names are resolved and held to the same classes by the browser driver
    /// on every request.
    pub fn allowed_url(&self, raw: &str) -> Option<Url> {
        self.admitted(raw, false)
    }

    /// Admission of an address a navigation may take a session to: `allowed_url`, or an address
    /// of an origin that is listed for transit only. Whether the session itself may go there is
    /// decided by the engine and the browser driver.
    pub fn navigable_url(&self, raw: &str) -> Option<Url> {
        self.admitted(raw, true)
    }

    fn admitted(&self, raw: &str, transit: bool) -> Option<Url> {
        browser_url(raw).filter(|url| {
            (self.permits(url)
                || transit
                    && self
                        .transit_origins
                        .contains(url.origin().ascii_serialization().as_str()))
                && if is_loopback(url) {
                    self.allow_loopback && loopback_url(raw).is_some()
                } else {
                    literal_address(url).is_none_or(|ip| {
                        public_address(ip) || (self.allow_private_network && private_address(ip))
                    })
                }
        })
    }

    /// Whether the approval host decides writes. Under `allowAllOperations`
    /// the host is still used for a human handoff, never for an operation.
    pub fn approver(&self) -> Option<&Broker> {
        self.broker.as_ref().filter(|_| !self.all_operations)
    }
}

pub(crate) struct BrowserRuntime {
    ttl: Duration,
    mode: BrowserLaunchMode,
    proxy: Option<BrowserProxy>,
}

pub(crate) fn native_runtime_settings(raw: Option<&str>) -> Result<BrowserRuntime, &'static str> {
    let Some(raw) = raw.filter(|text| !text.is_empty()) else {
        return Ok(BrowserRuntime {
            ttl: ttl(None)?,
            mode: BrowserLaunchMode::Headless,
            proxy: None,
        });
    };
    if raw.len() > 4096 {
        return Err("invalid native browser settings");
    }
    let settings: RuntimeSettings =
        serde_json::from_str(raw).map_err(|_| "invalid native browser settings")?;
    Ok(BrowserRuntime {
        ttl: ttl(settings.session_ttl_ms)?,
        mode: browser_launch_mode(settings.browser_headless),
        proxy: browser_proxy(
            settings.browser_proxy_server.as_deref(),
            settings.browser_proxy_connect_by_hostname == Some(true),
        )?,
    })
}

fn browser_proxy(
    address: Option<&str>,
    hostname: bool,
) -> Result<Option<BrowserProxy>, &'static str> {
    address
        .filter(|address| !address.is_empty())
        .map(|address| {
            BrowserProxy::parse(address, hostname)
                .map_err(|_| "invalid native browser proxy settings")
        })
        .transpose()
}

fn browser_launch_mode(headless: Option<bool>) -> BrowserLaunchMode {
    if headless == Some(false) {
        BrowserLaunchMode::Visible
    } else {
        BrowserLaunchMode::Headless
    }
}

fn ttl(ms: Option<u64>) -> Result<Duration, &'static str> {
    let ms = ms.unwrap_or(900_000);
    (1_000..=3_600_000)
        .contains(&ms)
        .then(|| Duration::from_millis(ms))
        .ok_or("sessionTtlMs must be between 1000 and 3600000")
}

impl Permissions {
    fn bounded(&self) -> bool {
        self.browser_origins.len() <= MAX_ORIGINS
            && self.browser_resource_origins.len() <= MAX_ORIGINS
            && self
                .browser_origins
                .iter()
                .chain(&self.browser_resource_origins)
                .all(|s| {
                    s.len() <= MAX_URL_BYTES
                        && browser_url(s).is_some_and(|u| {
                            u.host().is_some()
                                && u.path() == "/"
                                && u.query().is_none()
                                && u.fragment().is_none()
                        })
                })
            && self.desktop_app_id.encode_utf16().count() <= 4096
            && self.desktop_app_path.encode_utf16().count() <= 4096
            && bounded_labels(
                &self.consequential_allow_labels,
                &self.consequential_deny_labels,
            )
    }
}

fn bounded_labels(allow: &[String], deny: &[String]) -> bool {
    [allow, deny]
        .into_iter()
        .all(|labels| labels.len() <= 64 && labels.iter().all(|label| bounded_string(label, 64)))
}

fn executable(path: Option<PathBuf>) -> Result<Option<PathBuf>, &'static str> {
    if path.as_ref().is_some_and(|p| !p.is_absolute()) {
        return Err("browser executable must be an absolute path");
    }
    Ok(path)
}

fn origins(
    values: &[String],
    allowed: bool,
    strict: bool,
) -> Result<BTreeSet<String>, &'static str> {
    if values.len() > MAX_ORIGINS {
        return Err("too many browser origins");
    }
    let mut result = BTreeSet::new();
    for origin in values {
        match browser_url(origin)
            .filter(|u| u.path() == "/" && u.query().is_none() && u.fragment().is_none())
        {
            Some(url) if !is_loopback(&url) || (allowed && loopback_url(origin).is_some()) => {
                result.insert(url.origin().ascii_serialization());
            }
            _ if strict => {
                return Err(
                    "native browser origins must be explicit HTTP(S) origins; loopback requires allowLoopback and a literal HTTP address",
                );
            }
            _ => {}
        }
    }
    Ok(result)
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            host == "localhost" || host.ends_with(".localhost")
        }
        None => false,
    }
}

fn literal_address(url: &Url) -> Option<IpAddr> {
    match url.host() {
        Some(Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        _ => None,
    }
}

fn visual_selectors(
    entries: Vec<BrowserMaskSelectors>,
    capture_origins: &BTreeSet<String>,
    allow_loopback: bool,
) -> Result<BTreeMap<String, Vec<String>>, &'static str> {
    let invalid = "browser mask selectors require a unique configured capture origin and bounded static CSS selectors";
    if entries.len() > MAX_ORIGINS {
        return Err(invalid);
    }
    let mut result = BTreeMap::new();
    for entry in entries {
        let origin = origins(&[entry.origin], allow_loopback, true)?
            .into_iter()
            .next()
            .ok_or(invalid)?;
        if !capture_origins.contains(&origin)
            || !(1..=64).contains(&entry.selectors.len())
            || !entry
                .selectors
                .iter()
                .all(|selector| adl_chromium_driver::valid_mask_selector(selector))
            || result.insert(origin, entry.selectors).is_some()
        {
            return Err(invalid);
        }
    }
    Ok(result)
}

pub fn browser_url(raw: &str) -> Option<Url> {
    if raw.len() > MAX_URL_BYTES
        || raw
            .chars()
            .any(|c| c.is_ascii_control() || c == ' ' || c == '\\')
    {
        return None;
    }
    let (_, remainder) = raw.split_once("://")?;
    let authority = remainder.split(['/', '?', '#']).next()?;
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && !authority.contains(['@', '%'])
        && !authority.is_empty()
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default()? > 0)
        .then_some(url)
}

pub fn loopback_url(raw: &str) -> Option<Url> {
    if raw.len() > MAX_URL_BYTES || raw.contains(['\\', '\r', '\n', '\t', '\0']) {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let authority = raw.strip_prefix("http://")?.split(['/', '?', '#']).next()?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || authority.contains('@')
    {
        return None;
    }
    let literal = match url.host()? {
        Host::Ipv4(ip) if ip.is_loopback() => IpAddr::V4(ip).to_string(),
        Host::Ipv6(ip) if ip.is_loopback() => format!("[{ip}]"),
        _ => return None,
    };
    // Require the literal spelling rather than accepting WHATWG numeric aliases,
    // a rebinding-capable name, or a confusingly encoded authority.
    let suffix = authority.strip_prefix(&literal)?;
    if !suffix.is_empty()
        && !suffix
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    (url.port_or_known_default()? > 0).then_some(url)
}

fn bounded_string(value: &str, max_units: usize) -> bool {
    !value.is_empty() && !value.contains('\0') && value.encode_utf16().count() <= max_units
}

fn read_file(file: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let metadata = file.symlink_metadata().ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes as u64 {
        return None;
    }
    let fd = fs::File::open(file).ok()?;
    if !fd.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = Vec::new();
    fd.take(max_bytes as u64 + 1).read_to_end(&mut raw).ok()?;
    (raw.len() <= max_bytes).then_some(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn managed_browser_scope_enables_masked_views_and_only_authorized_ordinary_actions() {
        let dir = tempfile::tempdir().unwrap();
        let control = dir
            .path()
            .join("operation-control.json")
            .to_string_lossy()
            .into_owned();
        let epoch = "019abb91-7dbc-76d1-8a9b-171fc1fa5578";
        for (mode, all, ready, actions, forms) in [
            ("read_only", false, false, false, false),
            ("standard", false, false, true, false),
            // Without an approval host, ask works like standard: ordinary actions
            // only, writes stay refused.
            ("ask", false, false, true, false),
            ("ask", false, true, true, true),
            // The blanket grant needs no approval host, only a managed launch.
            ("standard", true, false, true, true),
            ("read_only", true, false, true, true),
            ("standard", true, true, true, true),
        ] {
            let mut env = BTreeMap::from([
                ("ADL_OPERATION_CONTROL".into(), control.clone()),
                ("ADL_OPERATION_EPOCH".into(), epoch.into()),
                ("ADL_NATIVE_BROWSER_JAVASCRIPT".into(), "1".into()),
                ("ADL_MCP_PERMISSIONS".into(), json!({"browserOrigins":["https://example.com"],
                    "operationMode":mode,"allowAllOperations":all,"consequentialDenyLabels":["Important"]}).to_string()),
            ]);
            if ready {
                env.extend([
                    ("ADL_APPROVAL_URL".into(), "http://127.0.0.1:54420".into()),
                    ("ADL_APPROVAL_TOKEN".into(), "a".repeat(43)),
                    ("ADL_APPROVAL_EPOCH".into(), epoch.into()),
                ]);
            }
            let config = Config::from_env(Some(&env)).unwrap();
            assert_eq!(
                config.browser_dom_actions, actions,
                "mode={mode}, all={all}, ready={ready}"
            );
            assert_eq!(config.forms, forms);
            assert_eq!(config.all_operations, all);
            assert_eq!(config.action_labels.unrestricted, all);
            assert_eq!(config.approver().is_some(), ready && !all);
            assert_eq!(
                config.visual_origins,
                BTreeSet::from(["https://example.com".to_owned()])
            );
            assert_eq!(config.action_labels.deny, ["Important"]);
            if ready {
                env.insert(
                    "ADL_APPROVAL_EPOCH".into(),
                    "019abb91-7dbc-76d1-8a9b-171fc1fa5579".into(),
                );
                let stale = Config::from_env(Some(&env)).unwrap();
                assert!(stale.broker.is_none());
                assert_eq!(stale.forms, all);
                // Ask without a working approval host is the standard tier.
                assert_eq!(stale.browser_dom_actions, all || mode == "ask");
            }

            env.remove("ADL_OPERATION_CONTROL");
            env.remove("ADL_OPERATION_EPOCH");
            let direct = Config::from_env(Some(&env)).unwrap();
            assert!(!direct.browser_dom_actions);
            assert!(!direct.all_operations);
            assert!(direct.visual_origins.is_empty());
        }
    }

    #[test]
    fn mask_selectors_are_scoped_to_unique_capture_origins() {
        let allowed = BTreeSet::from(["https://example.com".to_owned()]);
        let row = |origin: &str, selector: &str| BrowserMaskSelectors {
            origin: origin.into(),
            selectors: vec![selector.into()],
        };
        let scoped = visual_selectors(
            vec![row("https://EXAMPLE.com:443/", "#private")],
            &allowed,
            false,
        )
        .unwrap();
        assert_eq!(scoped["https://example.com"], ["#private"]);
        assert!(
            visual_selectors(
                vec![row("https://elsewhere.test", "#private")],
                &allowed,
                false
            )
            .is_err()
        );
        assert!(
            visual_selectors(
                vec![row("https://example.com", "#private:hover")],
                &allowed,
                false
            )
            .is_err()
        );
        assert!(
            visual_selectors(
                vec![
                    row("https://example.com", "#first"),
                    row("https://EXAMPLE.com/", "#second")
                ],
                &allowed,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn visible_runtime_keeps_defaults_and_requires_a_headless_trusted_input_launch() {
        assert_eq!(
            native_runtime_settings(None).unwrap().mode,
            BrowserLaunchMode::Headless
        );
        let runtime =
            native_runtime_settings(Some(r#"{"browserHeadless":false,"sessionTtlMs":2000}"#))
                .unwrap();
        assert_eq!(runtime.ttl, Duration::from_secs(2));
        assert_eq!(runtime.mode, BrowserLaunchMode::Visible);
        assert!(runtime.proxy.is_none());
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("visible.json");
        let mut config = json!({"browserHeadless":false,"browserJavaScript":true,
            "allowLoopback":true,"browserOrigins":["http://127.0.0.1:8896"],"allowBrowserDomActions":true});
        let argv = ["--config".into(), file.as_os_str().to_owned()];
        fs::write(&file, config.to_string()).unwrap();
        assert_eq!(
            Config::load(&argv).unwrap().browser_launch_mode,
            BrowserLaunchMode::Visible
        );
        config["allowBrowserTrustedClick"] = json!(true);
        fs::write(&file, config.to_string()).unwrap();
        assert!(matches!(
            Config::load(&argv),
            Err("native trusted browser input requires headless mode")
        ));
    }

    // docs/OPERATION_APPROVALS.md of the previous server: "standard: Ordinary semantic
    // click/fill/select/check/hover and supported keys on granted targets".
    #[test]
    fn a_managed_launch_offers_hover_and_keys_from_the_standard_tier_in_a_headless_browser() {
        let grants = |mode: &str, all: bool| {
            json!({"browserOrigins":["https://example.com"],"operationMode":mode,"allowAllOperations":all})
        };
        for (mode, all, offered) in [
            ("read_only", false, false),
            ("standard", false, true),
            // Without an approval host "ask" behaves like the standard tier.
            ("ask", false, true),
            ("read_only", true, true),
        ] {
            let config = Config::from_env(Some(&managed(grants(mode, all)))).unwrap();
            assert_eq!(config.browser_guarded_input, offered, "{mode} {all}");
            assert!(!config.browser_trusted_click && !config.browser_html5_drag);
        }
        // A person can type into a visible window, and page script is what proves each event.
        let mut visible = managed(grants("standard", false));
        visible.insert("ADL_MCP_RUNTIME_SETTINGS".into(), r#"{"browserHeadless":false}"#.into());
        let config = Config::from_env(Some(&visible)).unwrap();
        assert!(config.browser_dom_actions && !config.browser_guarded_input);
        let mut unscripted = managed(grants("standard", false));
        unscripted.remove("ADL_NATIVE_BROWSER_JAVASCRIPT");
        assert!(!Config::from_env(Some(&unscripted)).unwrap().browser_guarded_input);
        // A launch that is not managed, and a configuration file, grant them their own way.
        let mut direct = managed(grants("standard", false));
        direct.remove("ADL_OPERATION_CONTROL");
        direct.remove("ADL_OPERATION_EPOCH");
        assert!(!Config::from_env(Some(&direct)).unwrap().browser_guarded_input);
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file.json");
        fs::write(&file, json!({"browserJavaScript":true,"browserOrigins":["https://example.com"],
            "allowBrowserDomActions":true}).to_string()).unwrap();
        let config = Config::load(&["--config".into(), file.as_os_str().to_owned()]).unwrap();
        assert!(config.browser_dom_actions && !config.browser_guarded_input);
    }

    const EPOCH: &str = "019abb91-7dbc-76d1-8a9b-171fc1fa5578";

    /// The environment of an extension-managed launch with these grants.
    fn managed(permissions: serde_json::Value) -> BTreeMap<String, String> {
        let control = std::env::temp_dir().join("adl-operation-control.json");
        BTreeMap::from([
            (
                "ADL_OPERATION_CONTROL".into(),
                control.to_string_lossy().into_owned(),
            ),
            ("ADL_OPERATION_EPOCH".into(), EPOCH.into()),
            ("ADL_NATIVE_BROWSER_JAVASCRIPT".into(), "1".into()),
            ("ADL_MCP_PERMISSIONS".into(), permissions.to_string()),
        ])
    }

    fn with_helper(mut env: BTreeMap<String, String>) -> BTreeMap<String, String> {
        let helper = std::env::temp_dir().join("adl-helper.exe");
        env.insert(
            "ADL_BUNDLED_HELPER_PATH".into(),
            helper.to_string_lossy().into_owned(),
        );
        env.insert("ADL_BUNDLED_HELPER_SHA256".into(), "a".repeat(64));
        env
    }

    /// The defaults of package.json `contributes.configuration`.
    fn default_grants() -> serde_json::Value {
        json!({
            "browserOrigins":[], "browserResourceOrigins":[], "allowPersonalData":false,
            "desktopAppId":"", "desktopAppPath":"", "allowAllOperations":true,
            "operationMode":"standard", "allowPhysicalInput":true, "allowUnredactedImages":true,
            "allowLoopback":true, "allowPrivateNetwork":true, "allowAllBrowserOrigins":true,
            "allowAllApplications":true
        })
    }

    // tests/practical-defaults.test.ts: "trusted extension manifest enables
    // operations and URL/app access by default" and "broad extension access
    // requires no application or origin registration";
    // tests/default-access-browser.test.ts: capabilities report every origin.
    #[test]
    fn default_workspace_grants_reach_any_origin_and_application_without_registration() {
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../package.json")).unwrap(),
        )
        .unwrap();
        let properties = &manifest["contributes"]["configuration"]["properties"];
        for (key, value) in default_grants().as_object().unwrap() {
            assert_eq!(
                &properties[format!("agentdesklink.{key}")]["default"],
                value,
                "{key}"
            );
        }
        let config = Config::from_env(Some(&with_helper(managed(default_grants())))).unwrap();
        assert!(config.all_browser_origins && config.any_origin_capture);
        assert!(config.all_operations && config.action_labels.unrestricted);
        assert!(config.browser_dom_actions && config.forms && !config.browser_site_grants);
        assert!(config.allow_loopback && config.allow_private_network);
        assert!(!config.allow_personal_data);
        assert!(config.origins.is_empty());
        for url in [
            "https://example.com/any/path?q=1",
            "http://example.org/",
            "http://127.0.0.1:32145/path",
            "http://[::1]:8080/",
            "http://192.168.1.2/path",
            "http://10.0.0.7:8080/",
            "http://[fd00::1]/",
        ] {
            assert!(config.allowed_url(url).is_some(), "{url}");
        }
        // No grant reaches these, and loopback keeps its literal spelling.
        for url in [
            "http://localhost:3000/",
            "http://127.1:3000/",
            "https://127.0.0.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://0.0.0.0/",
            "http://224.0.0.1/",
            "http://[fe80::1]/",
            "https://user:secret@example.com/",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            assert!(config.allowed_url(url).is_none(), "{url}");
        }
        let desktop = config.desktop.as_ref().unwrap();
        assert!(desktop.all_applications);
        assert_eq!(desktop.app_id, "*");
        assert_eq!(desktop.app_path, desktop.helper);
        assert!(desktop.operation_mode == DesktopMode::All);
        assert!(desktop.visual.enabled && desktop.visual.allow_unredacted);
        assert_eq!(
            desktop.interactive.enabled,
            cfg!(any(windows, target_os = "macos"))
        );
        // The approval host is not consulted for operations under the grant.
        let mut approved = with_helper(managed(default_grants()));
        approved.extend([
            ("ADL_APPROVAL_URL".into(), "http://127.0.0.1:54420".into()),
            ("ADL_APPROVAL_TOKEN".into(), "a".repeat(43)),
            ("ADL_APPROVAL_EPOCH".into(), EPOCH.into()),
        ]);
        let config = Config::from_env(Some(&approved)).unwrap();
        assert!(config.broker.is_some() && config.approver().is_none());
        assert!(config.all_operations && !config.browser_site_grants);
    }

    // tests/default-access-browser.test.ts: "explicit loopback denial survives
    // the broad origin defaults"; tests/policy.test.ts: "private opt-in still
    // denies metadata and unrelated origins"; the private-network setting.
    #[test]
    fn loopback_and_private_network_follow_their_own_settings_under_broad_origins() {
        let mut grants = default_grants();
        grants["allowLoopback"] = json!(false);
        let config = Config::from_env(Some(&managed(grants))).unwrap();
        assert!(config.allowed_url("http://127.0.0.1:1234/").is_none());
        assert!(config.allowed_url("http://[::1]:1234/").is_none());
        assert!(config.allowed_url("http://192.168.1.2/").is_some());
        assert!(config.allowed_url("https://example.com/").is_some());

        let mut grants = default_grants();
        grants["allowPrivateNetwork"] = json!(false);
        let config = Config::from_env(Some(&managed(grants))).unwrap();
        for url in [
            "http://192.168.1.2/",
            "http://10.0.0.1/",
            "http://172.16.0.1/",
            "http://100.64.0.1/",
            "http://[fd00::1]/",
        ] {
            assert!(config.allowed_url(url).is_none(), "{url}");
        }
        assert!(config.allowed_url("http://127.0.0.1:1234/").is_some());
        assert!(config.allowed_url("https://example.com/").is_some());

        // An exact private origin needs the network grant as well, and the
        // grant never widens the origin list.
        let exact = |private: bool| {
            Config::from_env(Some(&managed(json!({
                "browserOrigins":["http://10.0.0.1"], "allowPrivateNetwork":private
            }))))
            .unwrap()
        };
        assert!(exact(true).allowed_url("http://10.0.0.1/page").is_some());
        assert!(exact(true).allowed_url("http://10.0.0.2/").is_none());
        assert!(exact(true).allowed_url("https://example.com/").is_none());
        assert!(exact(false).allowed_url("http://10.0.0.1/page").is_none());
    }

    // tests/practical-defaults.test.ts: "read-only broad browsing is
    // independent from write permissions"; tests/evaluation-permissions.test.ts:
    // "origin, operations, raw native images and physical input remain
    // independent grants".
    #[test]
    fn reach_operation_image_and_physical_input_grants_are_independent() {
        let config = Config::from_env(Some(&with_helper(managed(json!({
            "allowAllBrowserOrigins":true, "allowAllApplications":true,
            "operationMode":"read_only", "allowLoopback":true
        })))))
        .unwrap();
        assert!(config.all_browser_origins && !config.all_operations);
        assert!(!config.browser_dom_actions && !config.forms);
        assert!(config.allowed_url("http://127.0.0.1:32146/").is_some());
        let desktop = config.desktop.unwrap();
        assert!(desktop.all_applications && desktop.operation_mode == DesktopMode::ReadOnly);
        assert!(!desktop.visual.enabled && !desktop.interactive.enabled);

        // Operations never widen the origin or the application.
        let config = Config::from_env(Some(&with_helper(managed(json!({
            "browserOrigins":["http://127.0.0.1:8123"], "allowLoopback":true,
            "allowAllOperations":true
        })))))
        .unwrap();
        assert!(config.all_operations && !config.all_browser_origins);
        assert!(config.allowed_url("http://127.0.0.1:8123/path").is_some());
        assert!(config.allowed_url("http://127.0.0.1:8124/").is_none());
        assert!(config.desktop.is_none());

        let app = |extra: serde_json::Value| {
            let mut grants = json!({"desktopAppId":"test.app",
                "desktopAppPath":"/Applications/Test.app/Contents/MacOS/Test"});
            grants
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Config::from_env(Some(&with_helper(managed(grants))))
                .unwrap()
                .desktop
                .unwrap()
        };
        let semantic = app(json!({"allowAllOperations":true}));
        assert!(!semantic.all_applications && semantic.app_id == "test.app");
        assert!(semantic.operation_mode == DesktopMode::All);
        assert!(!semantic.visual.enabled && !semantic.interactive.enabled);
        let images = app(json!({"allowUnredactedImages":true}));
        assert!(images.visual.allow_unredacted && !images.interactive.enabled);
        // Physical input needs the window image, and a mode that permits
        // mutations without a per-action approval.
        let physical = app(json!({"allowPhysicalInput":true,"allowAllOperations":true}));
        assert!(!physical.interactive.enabled);
        let supported = cfg!(any(windows, target_os = "macos"));
        for (mode, all, expected) in [
            ("read_only", false, false),
            ("ask", false, supported),
            ("standard", false, supported),
            ("read_only", true, supported),
        ] {
            let desktop = app(json!({"allowPhysicalInput":true,"allowUnredactedImages":true,
                "operationMode":mode,"allowAllOperations":all}));
            assert_eq!(desktop.interactive.enabled, expected, "{mode} {all}");
            assert_eq!(desktop.can_interact(), expected && desktop.can_capture(), "{mode} {all}");
        }
        // Per-action approvals and every application never combine: the
        // approval host would itself be a target.
        let asking = |all_applications: bool| {
            let mut env = with_helper(managed(json!({"operationMode":"ask",
                "allowAllApplications":all_applications,"desktopAppId":"test.app",
                "desktopAppPath":"/Applications/Test.app/Contents/MacOS/Test",
                "allowPhysicalInput":true,"allowUnredactedImages":true})));
            env.extend([
                ("ADL_APPROVAL_URL".into(), "http://127.0.0.1:54420".into()),
                ("ADL_APPROVAL_TOKEN".into(), "a".repeat(43)),
                ("ADL_APPROVAL_EPOCH".into(), EPOCH.into()),
            ]);
            let config = Config::from_env(Some(&env)).unwrap();
            assert!(config.approver().is_some() && config.forms);
            config.desktop.unwrap()
        };
        assert!(asking(false).operation_mode == DesktopMode::Ask);
        let broad = asking(true);
        assert!(broad.all_applications && broad.operation_mode == DesktopMode::ReadOnly);
        assert!(!broad.interactive.enabled && !asking(false).interactive.enabled);
        // `allowPhysicalInput` off always blocks physical input.
        let off = app(json!({"allowPhysicalInput":false,"allowUnredactedImages":true,
            "allowAllOperations":true}));
        assert!(!off.interactive.enabled && !off.can_interact());
    }

    // tests/practical-defaults.test.ts: "an unused incomplete application
    // selection does not block broad application access";
    // tests/evaluation-permissions.test.ts: a wildcard application is no grant.
    #[test]
    fn application_selection_is_one_named_application_or_the_broad_grant() {
        let desktop = |grants: serde_json::Value| {
            Config::from_env(Some(&with_helper(managed(grants))))
                .unwrap()
                .desktop
        };
        let broad = desktop(json!({"allowAllApplications":true,
            "desktopAppId":"Old incomplete selection"}))
        .unwrap();
        assert!(broad.all_applications && broad.app_id == "*");
        assert!(desktop(json!({"desktopAppId":"Old incomplete selection"})).is_none());
        assert!(
            desktop(json!({"desktopAppId":"*","desktopAppPath":"/app","allowAllOperations":true}))
                .is_none()
        );
        let named = desktop(json!({"desktopAppId":"fixture","desktopAppPath":"/app"})).unwrap();
        assert!(!named.all_applications && named.app_id == "fixture");
        assert!(named.operation_mode == DesktopMode::ReadOnly);
        // Without the bundled helper no application grant takes effect.
        assert!(
            Config::from_env(Some(&managed(json!({"allowAllApplications":true}))))
                .unwrap()
                .desktop
                .is_none()
        );
    }

    // tests/practical-defaults.test.ts: "explicit false, missing and malformed
    // permission transports retain denial"; tests/evaluation-permissions.test.ts:
    // "enabling MCP alone grants no targets or elevated permissions" and
    // "malformed or oversized environment permissions fail closed";
    // tests/extension-permissions-mcp.test.ts: malformed permissions.
    #[test]
    fn missing_malformed_or_oversized_grants_deny_everything() {
        let denied = |config: Config| {
            assert!(!config.all_browser_origins && !config.all_operations);
            assert!(!config.allow_loopback && !config.allow_private_network);
            assert!(!config.allow_personal_data && !config.any_origin_capture);
            assert!(config.origins.is_empty() && config.desktop.is_none());
            assert!(!config.browser_dom_actions && !config.forms);
            assert!(config.allowed_url("https://example.com/").is_none());
        };
        let mut absent = with_helper(managed(json!({})));
        absent.remove("ADL_MCP_PERMISSIONS");
        denied(Config::from_env(Some(&absent)).unwrap());
        for raw in [
            String::new(),
            "{".into(),
            "[]".into(),
            "null".into(),
            json!({}).to_string(),
            json!({"allowAllOperations":"true"}).to_string(),
            json!({"allowAllBrowserOrigins":1,"allowLoopback":true}).to_string(),
            json!({"allowAllOperations":true,"browserOrigins":["https://example.com/path"]})
                .to_string(),
            json!({"allowAllOperations":true,"allowAllBrowserOrigins":true,"unknownGrant":true})
                .to_string(),
            json!({"allowAllOperations":false,"allowAllApplications":false,
                "allowAllBrowserOrigins":false})
            .to_string(),
            format!("{}{}", " ".repeat(CONFIG_BYTES), default_grants()),
        ] {
            let mut env = with_helper(managed(json!({})));
            env.insert("ADL_MCP_PERMISSIONS".into(), raw.clone());
            denied(Config::from_env(Some(&env)).unwrap());
        }
    }

    // The emergency stop must be able to revoke the grant that removes the
    // per-action confirmation: outside a managed launch it stays off.
    #[test]
    fn all_operations_requires_the_managed_operation_control() {
        let mut env = with_helper(managed(default_grants()));
        env.remove("ADL_OPERATION_CONTROL");
        env.remove("ADL_OPERATION_EPOCH");
        let direct = Config::from_env(Some(&env)).unwrap();
        assert!(!direct.all_operations && !direct.action_labels.unrestricted);
        assert!(!direct.browser_dom_actions && !direct.forms);
        assert!(direct.desktop.unwrap().operation_mode == DesktopMode::ReadOnly);
        // Reach grants are read like the exact origins they generalize.
        assert!(direct.all_browser_origins && !direct.any_origin_capture);
    }

    #[test]
    fn personal_data_grant_is_carried_to_the_runtime_configuration() {
        for granted in [false, true] {
            let config =
                Config::from_env(Some(&managed(json!({"allowPersonalData":granted})))).unwrap();
            assert_eq!(config.allow_personal_data, granted);
        }
    }
}
