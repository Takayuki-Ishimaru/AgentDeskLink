//! P5. Render commands for the webview (design 4.1).
//!
//! [`Presenter::render`] turns the panel state (the object the old host
//! posted as `state`) into the complete list of instructions that
//! `media/settings.js` applies. The script decides nothing; every wording,
//! visibility, lock, list and focus decision is made here.
//!
//! # The message
//!
//! `{"type": "render", "lang": "ja" | "en", "ops": [...], "persist"?: {...}}`
//!
//! Each instruction names one element by `id` and may carry:
//!
//! | Field | Effect in the webview |
//! |---|---|
//! | `text` | `textContent` |
//! | `hidden`, `disabled`, `checked`, `open` | the property of the same name |
//! | `busy` | the `aria-busy` attribute |
//! | `attrs` | `aria-label`, `title`, `placeholder`, `data-done` (`null` removes) |
//! | `value` | the value of an input or select, unless the user is typing in it |
//! | `rows` | keyed list rows `{key, cls?, attrs?, cells: [{tag, cls?, text, attrs?, disabled?, busy?, action?, send?}]}`; a row whose key stays is updated in place, so focus inside it is kept |
//! | `focus` | reveal (open the enclosing group), scroll to and focus the element |
//! | `rev` | makes the instruction a one-shot (see below) |
//! | `if`, `keep` | with `rev` and `value`: only replace a field that holds exactly `if`; `keep` marks the field as being edited afterwards |
//!
//! # Complete renders and one-shots
//!
//! The send queue keeps only the newest unsent `panel.post`, so a render must
//! never depend on an earlier one having arrived. Everything that describes
//! the state is therefore sent every time. What must happen once (opening a
//! group when a problem appears, moving focus, replacing what the user typed)
//! carries a `rev`: the webview applies such an instruction the first time it
//! sees that number and skips it afterwards, and this module keeps sending it
//! until a new webview announces itself with `ready`. A dropped render thus
//! loses nothing, and a repeated one does not fight the user.
//!
//! `persist` is merged into the webview's own state (`vscode.setState`); the
//! `ready` message brings that state back (the checklist's dismissal).

use super::core::{self, Operation};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Japanese,
    English,
}

impl Language {
    /// `ja` and `ja-*` are Japanese, everything else English: the rule of the
    /// panel markup for `vscode.env.language`.
    pub fn from_tag(tag: &str) -> Self {
        let bytes = tag.as_bytes();
        if bytes.eq_ignore_ascii_case(b"ja")
            || bytes
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"ja-"))
        {
            Self::Japanese
        } else {
            Self::English
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Japanese => "ja",
            Self::English => "en",
        }
    }
}

const REQUESTED: &str = "（要求 on / requested on）";

/// One language of a text written as "日本語 / English". Text without the
/// separator is the same in both languages.
pub fn localize(language: Language, text: &str) -> String {
    let (text, suffix) = match text.strip_suffix(REQUESTED) {
        Some(rest) if language == Language::Japanese => (rest, "（要求 on）"),
        Some(rest) => (rest, " (requested on)"),
        None => (text, ""),
    };
    let picked = match (text.split_once(" / "), language) {
        (None, _) => text,
        (Some((japanese, _)), Language::Japanese) => japanese,
        (Some((_, english)), Language::English) => english,
    };
    format!("{picked}{suffix}")
}

/// The origin of a text that is exactly an http(s) origin (an optional
/// trailing slash is allowed), with its host name.
fn exact_origin(raw: &str) -> Option<(String, String)> {
    let url = Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.contains(['?', '#'])
    {
        return None;
    }
    let (_, rest) = raw.split_once("://")?;
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains('/') {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    Some((url.origin().ascii_serialization(), host))
}

fn private_host(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() == 4
        && parts
            .iter()
            .all(|part| (1..=3).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit()))
    {
        let number = |index: usize| parts[index].parse::<u32>().unwrap_or(u32::MAX);
        let (a, b) = (number(0), number(1));
        return a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 100 && (64..=127).contains(&b));
    }
    // Unique local IPv6 addresses: fc00::/7.
    let bytes = host.as_bytes();
    bytes.len() > 5
        && bytes[0] == b'['
        && bytes[1].eq_ignore_ascii_case(&b'f')
        && matches!(bytes[2].to_ascii_lowercase(), b'c' | b'd')
        && bytes[3].is_ascii_hexdigit()
        && bytes[4].is_ascii_hexdigit()
        && bytes[5] == b':'
}

/// JavaScript truthiness, for values a hand-edited setting can hold.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `String(value)` for the values that reach a label.
fn display(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn strings(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// Mirrors the old renderer's `plain()`: no " / " inside a name, so it cannot
/// be mistaken for the language separator.
fn plain(value: &str) -> String {
    value.replace(" / ", "/")
}

/// The instructions of one render, merged per element.
#[derive(Default)]
struct Ops {
    list: Vec<Map<String, Value>>,
    index: BTreeMap<String, usize>,
}

impl Ops {
    fn entry(&mut self, id: &str) -> &mut Map<String, Value> {
        let index = match self.index.get(id) {
            Some(index) => *index,
            None => {
                let mut op = Map::new();
                op.insert("id".into(), json!(id));
                self.list.push(op);
                self.index.insert(id.to_owned(), self.list.len() - 1);
                self.list.len() - 1
            }
        };
        &mut self.list[index]
    }

    fn set(&mut self, id: &str, field: &str, value: impl Into<Value>) {
        self.entry(id).insert(field.to_owned(), value.into());
    }

    fn text(&mut self, id: &str, text: impl Into<String>) {
        self.set(id, "text", text.into());
    }

    fn attr(&mut self, id: &str, name: &str, value: impl Into<Value>) {
        let attrs = self
            .entry(id)
            .entry("attrs")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(attrs) = attrs {
            attrs.insert(name.to_owned(), value.into());
        }
    }

    /// A control that is disabled while its save runs or while it is locked.
    fn control(&mut self, id: &str, busy: bool, locked: bool) {
        self.set(id, "disabled", busy || locked);
        self.set(id, "busy", busy);
    }

    /// An instruction of its own, applied once per `rev`.
    fn once(&mut self, id: &str, rev: u64, fields: Value) {
        let mut op = Map::new();
        op.insert("id".into(), json!(id));
        op.insert("rev".into(), json!(rev));
        if let Value::Object(fields) = fields {
            op.extend(fields);
        }
        self.list.push(op);
    }
}

fn cell(tag: &str, class: &str, text: impl Into<String>) -> Value {
    let mut cell = json!({ "tag": tag, "text": text.into() });
    if !class.is_empty() {
        cell["cls"] = json!(class);
    }
    cell
}

fn span(text: impl Into<String>) -> Value {
    cell("span", "", text)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Picked {
    path: String,
    id: Option<String>,
    replace_id: bool,
    rev: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusTarget {
    Element(&'static str),
    /// After "dismiss": the control that shows the checklist again.
    Dismissed,
    /// After "show again": the first open step, or the dismiss button.
    Reopened,
}

/// Which of the two origin inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginKind {
    Navigation = 0,
    Resource = 1,
}

const SETUP_STEPS: [&str; 3] = ["mcp", "origin", "tier"];
const DESKTOP_CONTROLS: [&str; 7] = [
    "allow-all-applications",
    "desktop-app-id",
    "desktop-app-path",
    "desktop-browse",
    "desktop-save",
    "desktop-clear",
    "allow-physical-input",
];

const OS_HINT_DARWIN: &str = "macOS: アプリ ID は Bundle Identifier（例: com.apple.calculator）、パスは .app の中の Contents/MacOS/<実行ファイル> です。「参照…」で .app を選ぶと自動で解決し、ID も提案します。 / macOS: the app ID is the bundle identifier (for example com.apple.calculator) and the path is Contents/MacOS/<executable> inside the .app. Browse… resolves a selected .app for you and suggests the ID.";
const OS_HINT_WIN32: &str = "Windows: アプリ ID は AI に見せる名前（ラベル）で、128 文字以内で自由に付けられます。実際の対象は .exe のフルパスで固定されます。 / Windows: the app ID is the label shown to the AI (up to 128 characters, your choice). The app itself is pinned by the exact path of its .exe.";
const OS_HINT_LINUX: &str = "Linux: アプリ ID は AT-SPI のアプリケーション名、パスは実行ファイルの絶対パス（readlink /proc/<pid>/exe の結果。Python 製アプリはインタープリターのパス）です。 / Linux: the app ID is the AT-SPI application name and the path is the absolute path of the executable (the result of readlink /proc/<pid>/exe; for Python apps, the interpreter).";
const OS_HINT_OTHER: &str = "アプリ ID と実行ファイルの絶対パスを指定します。 / Enter the app ID and the absolute path of the executable.";

/// The presentation state of one webview: what is not a setting and not host
/// state, but still decides what the panel shows (language, the text typed
/// into the origin field, the dismissed checklist, groups that already opened
/// for a problem, a picked application waiting to be saved).
pub struct Presenter {
    default_language: Language,
    language: Language,
    /// `[id, attribute or "text", bilingual text]` of the static markup.
    localized: Vec<(String, String, String)>,
    setup_dismissed: bool,
    persist: bool,
    origin_typed: String,
    /// Whether a problem was present at the last render, by group key.
    seen: BTreeMap<&'static str, bool>,
    /// One-shot "open this group", by element id.
    opened: BTreeMap<&'static str, u64>,
    pick: Option<Picked>,
    pick_notes: Vec<String>,
    desktop_cleared: Option<u64>,
    /// The text of an "add" that is being saved.
    adding: [Option<String>; 2],
    /// One-shot "empty the input if it still holds this text".
    added: [Option<(u64, String)>; 2],
    focus: Option<(FocusTarget, u64)>,
    clients_configured: Option<String>,
    next_rev: u64,
}

impl Presenter {
    /// `language` is `vscode.env.language`. `rev_base` makes the one-shot
    /// numbers of this process different from those of an earlier sidecar,
    /// whose webview may still be open.
    pub fn new(language: &str, rev_base: u64) -> Self {
        let language = Language::from_tag(language);
        Self {
            default_language: language,
            language,
            localized: Vec::new(),
            setup_dismissed: false,
            persist: false,
            origin_typed: String::new(),
            seen: BTreeMap::new(),
            opened: BTreeMap::new(),
            pick: None,
            pick_notes: Vec::new(),
            desktop_cleared: None,
            adding: [None, None],
            added: [None, None],
            focus: None,
            clients_configured: None,
            next_rev: rev_base,
        }
    }

    fn rev(&mut self) -> u64 {
        self.next_rev += 1;
        self.next_rev
    }

    /// The bilingual static text of the markup (`localized` of the panel
    /// markup operation).
    pub fn set_localized(&mut self, localized: &Value) {
        self.localized = localized
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                Some((
                    entry[0].as_str()?.to_owned(),
                    entry[1].as_str()?.to_owned(),
                    entry[2].as_str()?.to_owned(),
                ))
            })
            .collect();
    }

    /// A new webview announced itself. Nothing of the previous one applies:
    /// its fields are empty again, its groups are collapsed and it has seen
    /// no one-shot. `saved` is what the webview kept with `vscode.setState`.
    pub fn ready(&mut self, saved: &Value) {
        let localized = std::mem::take(&mut self.localized);
        let next_rev = self.next_rev;
        *self = Self::new(self.default_language.code(), next_rev);
        self.localized = localized;
        self.setup_dismissed = saved["setupDismissed"] == true;
    }

    pub fn set_language(&mut self, code: &str) {
        self.language = Language::from_tag(code);
    }

    /// What the user has typed into the navigation origin field so far.
    pub fn origin_input(&mut self, text: &str) {
        self.origin_typed = text.to_owned();
    }

    pub fn setup_dismiss(&mut self) {
        self.setup_dismissed = true;
        self.persist = true;
        let rev = self.rev();
        self.focus = Some((FocusTarget::Dismissed, rev));
    }

    pub fn setup_reopen(&mut self) {
        self.setup_dismissed = false;
        self.persist = true;
        let rev = self.rev();
        self.focus = Some((FocusTarget::Reopened, rev));
    }

    /// A checklist button: go to the control of that step.
    pub fn setup_go(&mut self, step: &str) {
        let target = match step {
            "mcp" => "enabled",
            "origin" => "origin-input",
            "tier" => "operation-mode",
            _ => return,
        };
        let rev = self.rev();
        self.focus = Some((FocusTarget::Element(target), rev));
    }

    /// The open dialog resolved to an application. It only fills the fields;
    /// nothing is saved until the user presses Save.
    pub fn picked(&mut self, path: &str, id: Option<&str>, replace_id: bool, notes: &[String]) {
        let rev = self.rev();
        self.pick = Some(Picked {
            path: path.to_owned(),
            id: id.filter(|id| !id.is_empty()).map(str::to_owned),
            replace_id,
            rev,
        });
        self.pick_notes = notes.to_vec();
        self.desktop_cleared = None;
    }

    /// The user pressed Save: what was picked is now what was typed.
    pub fn desktop_saving(&mut self) {
        self.pick = None;
        self.pick_notes.clear();
        self.desktop_cleared = None;
    }

    /// The user pressed Clear: both fields are emptied at once and stay
    /// empty until the saved values agree.
    pub fn desktop_clearing(&mut self) {
        self.pick = None;
        self.pick_notes.clear();
        let rev = self.rev();
        self.desktop_cleared = Some(rev);
    }

    /// The user asked to add `typed`. When the save has ended and the origin
    /// is in the saved list, the input is emptied; a rejected text stays so
    /// that it can be corrected.
    pub fn adding(&mut self, kind: OriginKind, typed: &str) {
        self.adding[kind as usize] = Some(typed.to_owned());
    }

    fn open_on_problem(&mut self, key: &'static str, details: &'static str, problem: bool) {
        let was = self.seen.insert(key, problem) == Some(true);
        if problem && !was {
            let rev = self.rev();
            self.opened.insert(details, rev);
        }
    }

    /// The complete render for `state` at `now_ms` (milliseconds since the
    /// Unix epoch; standing grants count down against it).
    pub fn render(&mut self, state: &Value, now_ms: i64) -> Value {
        let language = self.language;
        let loc = |text: &str| localize(language, text);
        let parts = |texts: &[&str]| {
            texts
                .iter()
                .map(|text| loc(text))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let busy = |key: &str| state["busy"][key] == true;
        let object = |key: &str| state.get(key).filter(|value| value.is_object());
        let settings = object("settings");
        let status = object("status");
        let permissions = object("permissions");
        let view = core::call(
            Operation::PanelView,
            &json!({
                "settings": state["settings"],
                "permissions": state["permissions"],
                "stopped": state["stopped"],
                "trusted": state["trusted"],
                "hasFolder": state["hasFolder"],
                "browser": state["browser"],
                "clients": state["clients"],
                "status": state["status"],
            }),
        )
        .unwrap_or(Value::Null);
        let mut ops = Ops::default();

        // Static text that a style sheet cannot translate.
        ops.set("ui-language", "value", language.code());
        for (id, name, text) in &self.localized {
            if name == "text" {
                ops.text(id, loc(text));
            } else {
                ops.attr(id, name, loc(text));
            }
        }

        // Locks: workspace settings need a trusted folder; user settings and
        // the emergency stop never do.
        let workspace_ok = state["trusted"] != false && state["hasFolder"] != false;
        let locked = !workspace_ok;
        ops.control("enabled", busy("enabled"), locked);
        ops.control("auto-update", busy("auto"), false);
        ops.control("check-updates", busy("check"), false);
        ops.control("check-now", busy("checkNow"), false);
        ops.control("resume-operations", busy("resume"), false);
        ops.set("emergency-stop", "busy", busy("stop"));
        ops.text(
            "enabled-hint",
            loc(if workspace_ok {
                "変更はこのワークスペースに保存されます。 / Changes are saved to this workspace."
            } else {
                "信頼済みワークスペースで利用できます。 / Open a trusted workspace to change this."
            }),
        );
        for id in ["origin-add", "resource-origin-add"] {
            ops.control(id, busy("origins"), locked);
        }
        for id in ["origin-input", "resource-origin-input"] {
            ops.set(id, "disabled", locked || busy("origins"));
        }
        for id in [
            "allow-all-browser-origins",
            "allow-loopback",
            "allow-private-network",
            "allow-personal-data",
        ] {
            ops.control(id, busy("origins"), locked);
        }
        for id in [
            "session-idle-minutes",
            "browser-headless",
            "browser-proxy-server",
            "browser-proxy-connect-hostname",
        ] {
            ops.control(id, busy("runtime"), locked);
        }
        ops.control("operation-mode", busy("operationMode"), locked);
        for id in DESKTOP_CONTROLS {
            ops.control(id, busy("desktop"), locked);
        }
        // Window images also need a helper that can capture the target.
        let images_locked = match permissions {
            Some(permissions) => permissions["nativeControls"]["windowImagesEditable"] != true,
            None => locked,
        };
        ops.control("allow-unredacted-images", busy("desktop"), images_locked);

        let stopped = state["stopped"] == true;
        ops.set("resume-operations", "hidden", !stopped);
        ops.set("stopped-status", "hidden", !stopped);

        if let Some(settings) = settings {
            for (id, key) in [
                ("enabled", "enabled"),
                ("auto-update", "autoUpdate"),
                ("check-updates", "checkForUpdates"),
                ("allow-all-browser-origins", "allowAllBrowserOrigins"),
                ("allow-all-applications", "allowAllApplications"),
                ("allow-loopback", "allowLoopback"),
                ("allow-private-network", "allowPrivateNetwork"),
                ("allow-personal-data", "allowPersonalData"),
                ("browser-headless", "browserHeadless"),
                (
                    "browser-proxy-connect-hostname",
                    "browserProxyConnectByHostname",
                ),
                ("allow-physical-input", "allowPhysicalInput"),
                ("allow-unredacted-images", "allowUnredactedImages"),
            ] {
                if let Some(flag) = settings[key].as_bool() {
                    ops.set(id, "checked", flag);
                }
            }
            let origins = strings(&settings["browserOrigins"]);
            let resources = strings(&settings["browserResourceOrigins"]);
            ops.set(
                "origins-list",
                "rows",
                origin_rows(language, &origins, "removeBrowserOrigin", "origin"),
            );
            ops.set(
                "resource-origins-list",
                "rows",
                origin_rows(
                    language,
                    &resources,
                    "removeBrowserResourceOrigin",
                    "resource origin",
                ),
            );
            // A finished add: empty the input when the origin was accepted.
            if !busy("origins") {
                for (kind, saved) in [&origins, &resources].into_iter().enumerate() {
                    let Some(typed) = self.adding[kind].take() else {
                        continue;
                    };
                    let accepted = exact_origin(&typed)
                        .is_some_and(|(origin, _)| saved.contains(&origin.as_str()));
                    if accepted {
                        let rev = self.rev();
                        self.added[kind] = Some((rev, typed));
                    }
                }
            }

            // Which grant the typed origin would need. A hint disappears
            // once its grant is on.
            let host = exact_origin(self.origin_typed.trim())
                .map(|(_, host)| host)
                .unwrap_or_default();
            let loopback = matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]");
            let suggest_loopback = loopback && settings["allowLoopback"] != true;
            let suggest_private = !loopback
                && !host.is_empty()
                && private_host(&host)
                && settings["allowPrivateNetwork"] != true;
            ops.set("loopback-suggestion", "hidden", !suggest_loopback);
            ops.set("private-network-suggestion", "hidden", !suggest_private);
            // The hints point at toggles inside "More grants".
            self.open_on_problem(
                "suggest",
                "grants-details",
                suggest_loopback || suggest_private,
            );

            if let Some(minutes) = settings["sessionIdleMinutes"].as_f64() {
                ops.set("session-idle-minutes", "value", display_number(minutes));
            }
            if let Some(proxy) = settings["browserProxyServer"].as_str() {
                ops.set("browser-proxy-server", "value", proxy);
            }
            if settings["operationMode"].is_string() {
                let selected = permissions
                    .and_then(|permissions| permissions["nativeControls"]["selectedMode"].as_str())
                    .filter(|mode| !mode.is_empty())
                    .unwrap_or("read_only");
                ops.set("operation-mode", "value", selected);
            }
            if let (Some(minutes), Some(headless)) = (
                settings["sessionIdleMinutes"].as_f64(),
                settings["browserHeadless"].as_bool(),
            ) {
                let minutes = display_number(minutes);
                let proxy = settings["browserProxyServer"].as_str().unwrap_or("");
                let by_host =
                    !proxy.is_empty() && settings["browserProxyConnectByHostname"] == true;
                ops.text(
                    "session-idle-effective",
                    match language {
                        Language::Japanese => format!(
                            "有効値: {minutes} 分、{}、プロキシ: {}{}",
                            if headless {
                                "ヘッドレス"
                            } else {
                                "画面あり"
                            },
                            if proxy.is_empty() { "なし" } else { proxy },
                            if by_host {
                                "（CONNECT はホスト名）"
                            } else {
                                ""
                            },
                        ),
                        Language::English => format!(
                            "Effective: {minutes} minutes; {}; proxy: {}{}",
                            if headless { "headless" } else { "headful" },
                            if proxy.is_empty() { "none" } else { proxy },
                            if by_host {
                                " (CONNECT by hostname)"
                            } else {
                                ""
                            },
                        ),
                    },
                );
            }

            // Desktop application: the saved pair. A field the user is
            // editing is left alone by the webview.
            ops.set(
                "desktop-app-id",
                "value",
                settings["desktopAppId"].as_str().unwrap_or(""),
            );
            ops.set(
                "desktop-app-path",
                "value",
                settings["desktopAppPath"].as_str().unwrap_or(""),
            );
            if let Some(app) = settings["desktopAppId"].as_str() {
                ops.text(
                    "desktop-state",
                    if app.is_empty() {
                        loc("未設定 / Not set")
                    } else {
                        plain(app)
                    },
                );
            }
        }

        if settings.is_some() || state["platform"].is_string() {
            ops.text(
                "desktop-os-hint",
                loc(match state["platform"].as_str() {
                    Some("darwin") => OS_HINT_DARWIN,
                    Some("win32") => OS_HINT_WIN32,
                    Some("linux") => OS_HINT_LINUX,
                    _ => OS_HINT_OTHER,
                }),
            );
        }
        let host_notice = status
            .and_then(|status| status["desktopNotice"].as_str())
            .unwrap_or("");
        let notices: Vec<&str> = std::iter::once(host_notice)
            .chain(self.pick_notes.iter().map(String::as_str))
            .filter(|note| !note.is_empty())
            .collect();
        ops.text("desktop-notice", parts(&notices));

        if state["browser"].is_object() {
            self.render_browser(&mut ops, &view["browser"], busy("browser"));
        }
        if let Some(permissions) = permissions {
            render_permissions(language, &mut ops, permissions);
        }

        // Standing site-write grants: listed and revocable, never created here.
        let grants = live_grants(&state["grants"], now_ms);
        if state["grants"].is_array() {
            let rows: Vec<Value> = grants
                .iter()
                .map(|grant| grant_row(language, grant, now_ms, busy("grants")))
                .collect();
            ops.set("site-grants", "hidden", rows.is_empty());
            ops.set("site-grants", "rows", rows);
        }

        if state["clients"].is_object() {
            self.render_clients(&mut ops, &view["clients"], busy("clients"), locked);
        }

        if let Some(status) = status {
            for (id, key) in [
                ("version", "version"),
                ("mcp-status", "mcp"),
                ("update-status", "update"),
                ("enabled-error", "enabledError"),
                ("origins-error", "originsError"),
                ("runtime-settings-error", "runtimeError"),
                ("operation-mode-error", "operationModeError"),
                ("global-error", "globalError"),
                ("desktop-error", "desktopError"),
                ("mcp-error", "mcpError"),
            ] {
                ops.text(id, loc(status[key].as_str().unwrap_or("")));
            }
        }

        // "What the AI can do now".
        let pick =
            |text: &Value| -> String { text[language.code()].as_str().unwrap_or("").to_owned() };
        if view["summaryText"].is_object() {
            let mut summary = pick(&view["summaryText"]);
            let note = &view["standingGrantText"][if grants.len() == 1 { "one" } else { "many" }];
            if !grants.is_empty() && note.is_object() {
                summary.push_str(&pick(note).replace("{count}", &grants.len().to_string()));
            }
            ops.text("ai-summary", summary);
        }
        let extra = &view["extraText"];
        ops.text(
            "ai-summary-extra",
            if extra.is_object() {
                pick(extra)
            } else {
                String::new()
            },
        );
        ops.set("ai-summary-extra", "hidden", !extra.is_object());

        // First-run checklist.
        let setup = &view["setup"];
        let known = setup["known"] == true;
        let done: Vec<bool> = SETUP_STEPS
            .iter()
            .map(|step| setup[*step] == true)
            .collect();
        let count = done.iter().filter(|done| **done).count();
        let complete = count == done.len();
        for (step, done) in SETUP_STEPS.iter().zip(&done) {
            ops.text(&format!("setup-mark-{step}"), if *done { "✓" } else { "○" });
            ops.text(
                &format!("setup-state-{step}"),
                loc(if *done {
                    "完了 / Done"
                } else {
                    "未完了 / To do"
                }),
            );
            ops.attr(
                &format!("setup-step-{step}"),
                "data-done",
                if *done { "true" } else { "false" },
            );
            ops.set(&format!("setup-go-{step}"), "hidden", *done);
        }
        ops.text(
            "setup-progress",
            match language {
                Language::Japanese => format!("{count}/{} 完了", done.len()),
                Language::English => format!("{count} of {} done", done.len()),
            },
        );
        let checklist_hidden = !known || complete || self.setup_dismissed;
        let reopen_hidden = !known || complete || !self.setup_dismissed;
        ops.set("setup-checklist", "hidden", checklist_hidden);
        ops.set("setup-reopen", "hidden", reopen_hidden);

        // A collapsed group opens by itself when a problem or an elevated
        // grant appears inside it: once per appearance, so that the user can
        // close it again.
        let groups = &view["groups"];
        self.open_on_problem("reasons", "permissions-details", groups["reasons"] == true);
        self.open_on_problem("grants", "grants-details", groups["grants"] == true);
        self.open_on_problem("desktop", "desktop-details", groups["desktop"] == true);
        self.open_on_problem("runtime", "advanced-details", groups["runtime"] == true);

        // One-shots, after the state they act on.
        for (id, rev) in &self.opened {
            ops.once(id, *rev, json!({ "open": true }));
        }
        if let Some(pick) = &self.pick {
            ops.once(
                "desktop-app-path",
                pick.rev,
                json!({ "value": pick.path, "keep": true }),
            );
            if let Some(id) = &pick.id {
                let mut fields = json!({ "value": id, "keep": true });
                if !pick.replace_id {
                    // An id the user already typed stays.
                    fields["if"] = json!("");
                }
                ops.once("desktop-app-id", pick.rev, fields);
            }
        }
        if let Some(rev) = self.desktop_cleared {
            for id in ["desktop-app-id", "desktop-app-path"] {
                ops.once(id, rev, json!({ "value": "", "keep": true }));
            }
        }
        for (id, added) in ["origin-input", "resource-origin-input"]
            .into_iter()
            .zip(&self.added)
        {
            if let Some((rev, typed)) = added {
                ops.once(id, *rev, json!({ "value": "", "if": typed }));
            }
        }
        if let Some((target, rev)) = self.focus {
            let id = match target {
                FocusTarget::Element(id) => Some(id.to_owned()),
                FocusTarget::Dismissed => (!reopen_hidden).then(|| "setup-reopen".to_owned()),
                FocusTarget::Reopened => Some(
                    SETUP_STEPS
                        .iter()
                        .zip(&done)
                        .find(|(_, done)| !**done)
                        .map_or_else(
                            || "setup-dismiss".to_owned(),
                            |(step, _)| format!("setup-go-{step}"),
                        ),
                ),
            };
            if let Some(id) = id {
                ops.once(&id, rev, json!({ "focus": true }));
            }
        }

        let mut message = json!({
            "type": "render",
            "lang": language.code(),
            "ops": ops.list,
        });
        if self.persist {
            message["persist"] = json!({ "setupDismissed": self.setup_dismissed });
        }
        message
    }

    fn render_browser(&mut self, ops: &mut Ops, browser: &Value, busy: bool) {
        let language = self.language;
        let loc = |text: &str| localize(language, text);
        let visible = browser["visible"] == true;
        ops.set("browser-setup", "hidden", !visible);
        if !visible {
            return;
        }
        let busy_now = browser["preparing"] == true || busy;
        ops.text(
            "browser-setup-status",
            strings(&browser["status"])
                .into_iter()
                .map(loc)
                .collect::<Vec<_>>()
                .join(" "),
        );
        let hosts: Vec<Value> = browser["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, host)| {
                json!({
                    "key": format!("host-{index}"),
                    "cells": [
                        span(host["name"].as_str().unwrap_or("")),
                        span(loc(host["note"].as_str().unwrap_or(""))),
                    ],
                })
            })
            .collect();
        ops.set("browser-hosts", "rows", hosts);
        ops.control("browser-retry", busy_now, false);
        ops.control("browser-use-auto", busy_now, false);
        ops.set(
            "browser-use-auto",
            "hidden",
            browser["showAutomatic"] != true,
        );
        ops.set(
            "browser-installed-empty",
            "hidden",
            browser["showInstalledEmpty"] != true,
        );
        let installed: Vec<Value> = browser["installed"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, item)| {
                let mut cells = vec![
                    cell("span", "browser-name", item["name"].as_str().unwrap_or("")),
                    cell("span", "browser-path", item["path"].as_str().unwrap_or("")),
                ];
                if let Some(notice) = item["notice"].as_str().filter(|notice| !notice.is_empty()) {
                    cells.push(cell("span", "browser-note", loc(notice)));
                }
                let choice = &item["choice"];
                if choice.is_object() {
                    let mut button = cell(
                        "button",
                        "secondary",
                        loc(choice["text"].as_str().unwrap_or("")),
                    );
                    button["disabled"] = json!(busy_now || choice["selected"] == true);
                    button["action"] = json!("useInstalledBrowser");
                    // Only the id is ever sent back, never a path.
                    button["send"] = json!({ "id": choice["id"] });
                    cells.push(button);
                }
                json!({
                    "key": format!("browser-{index}"),
                    "cls": "browser-item",
                    "cells": cells,
                })
            })
            .collect();
        ops.set("browser-installed", "rows", installed);
        ops.text(
            "browser-compat",
            loc(browser["compatibility"].as_str().unwrap_or("")),
        );
    }

    fn render_clients(&mut self, ops: &mut Ops, clients: &Value, busy: bool, locked: bool) {
        let language = self.language;
        let loc = |text: &str| localize(language, text);
        if !clients.is_object() {
            return;
        }
        let rows: Vec<Value> = clients["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, client)| {
                let mut row = json!({
                    "key": format!("client-{index}"),
                    "cells": [
                        span(client["name"].as_str().unwrap_or("")),
                        span(loc(client["statusText"].as_str().unwrap_or(""))),
                    ],
                });
                let message = client["message"].as_str().unwrap_or("");
                row["attrs"] = json!({
                    "title": if message.is_empty() { Value::Null } else { json!(message) },
                });
                row
            })
            .collect();
        ops.set("clients-list", "rows", rows);
        let problem = clients["problem"].as_str().unwrap_or("");
        ops.text("clients-error", loc(problem));
        self.open_on_problem("clients", "clients-details", !problem.is_empty());
        ops.text(
            "clients-status",
            strings(&clients["status"])
                .into_iter()
                .map(loc)
                .collect::<Vec<_>>()
                .join(" "),
        );
        // While an update runs the count of the collapsed heading stays.
        if let Some(configured) = clients["configured"].as_str() {
            self.clients_configured = Some(configured.to_owned());
        }
        if let Some(configured) = &self.clients_configured {
            ops.text("clients-state", loc(configured));
        }
        let busy_now = clients["busy"] == true || busy;
        ops.control("clients-enable", busy_now, locked);
        ops.control("clients-refresh", busy_now, false);
        // Disabling stays available while another operation is preparing.
    }
}

/// A whole number of minutes without a trailing ".0".
fn display_number(number: f64) -> String {
    if number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        number.to_string()
    }
}

fn origin_rows(language: Language, origins: &[&str], action: &str, label: &str) -> Vec<Value> {
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    origins
        .iter()
        .map(|origin| {
            // Keys must be unique even when a hand-edited list repeats an origin.
            let repeat = seen.entry(*origin).or_insert(0);
            *repeat += 1;
            let key = if *repeat == 1 {
                (*origin).to_owned()
            } else {
                format!("{origin}#{repeat}")
            };
            let mut remove = cell("button", "secondary", localize(language, "削除 / Remove"));
            remove["attrs"] = json!({
                "aria-label": localize(
                    language,
                    &format!("許可元を削除 / Remove {label} {origin}"),
                ),
            });
            remove["action"] = json!(action);
            remove["send"] = json!({ "origin": origin });
            json!({ "key": key, "cells": [span(*origin), remove] })
        })
        .collect()
}

/// The grants that are well formed and have time left.
fn live_grants(grants: &Value, now_ms: i64) -> Vec<&Value> {
    grants
        .as_array()
        .into_iter()
        .flatten()
        .filter(|grant| {
            grant["id"].is_string()
                && grant["origin"]
                    .as_str()
                    .is_some_and(|origin| !origin.is_empty())
                && grant["uses"].is_number()
                && grant["expires_at"]
                    .as_f64()
                    .is_some_and(|expires| expires > now_ms as f64)
        })
        .collect()
}

fn grant_row(language: Language, grant: &Value, now_ms: i64, busy: bool) -> Value {
    let origin = grant["origin"].as_str().unwrap_or("");
    let left = grant["expires_at"].as_f64().unwrap_or(0.0) - now_ms as f64;
    let minutes = (left / 60_000.0).ceil().max(0.0) as i64;
    let uses = grant["uses"].as_f64().unwrap_or(0.0).trunc().max(0.0) as i64;
    let mut revoke = cell(
        "button",
        "secondary",
        localize(language, "取り消す / Revoke"),
    );
    revoke["attrs"] = json!({
        "aria-label": localize(
            language,
            &format!("書き込みの継続許可を取り消す / Revoke standing write grant {origin}"),
        ),
    });
    revoke["disabled"] = json!(busy);
    revoke["busy"] = json!(busy);
    revoke["action"] = json!("revokeSiteGrant");
    revoke["send"] = json!({ "id": grant["id"] });
    json!({
        "key": grant["id"],
        "cells": [
            span(origin),
            span(match language {
                Language::Japanese => format!("残り {minutes} 分・{uses} 回使用"),
                Language::English => format!("{minutes} min left, used {uses} times"),
            }),
            revoke,
        ],
    })
}

/// The effective-permission list: eight rows of label and value, all text.
fn render_permissions(language: Language, ops: &mut Ops, permissions: &Value) {
    let loc = |text: &str| localize(language, text);
    let requested = Some(&permissions["requested"])
        .filter(|value| truthy(value))
        .unwrap_or(permissions);
    let p = Some(&permissions["effective"])
        .filter(|value| truthy(value))
        .unwrap_or(permissions);
    let origins = p["browserOrigins"]
        .as_array()
        .filter(|list| !list.is_empty());
    const ROWS: [(&str, &str, &str, &str); 8] = [
        (
            "origins",
            "ブラウザの許可元 / Browser origins",
            "",
            "なし / none",
        ),
        ("app", "ネイティブアプリ / Native app", "", "なし / none"),
        (
            "operations",
            "全操作 / All operations",
            "allowAllOperations",
            "許可リストのみ / allowlists only",
        ),
        (
            "physical",
            "物理入力 / Physical input",
            "allowPhysicalInput",
            "オフ / off",
        ),
        (
            "images",
            "無加工ネイティブ画像 / Unredacted native images",
            "allowUnredactedImages",
            "無効 / disabled",
        ),
        (
            "loopback",
            "ループバック / Loopback",
            "allowLoopback",
            "オフ / off",
        ),
        (
            "private",
            "プライベート網 / Private network",
            "allowPrivateNetwork",
            "オフ / off",
        ),
        ("mode", "操作段階 / Operation tier", "", ""),
    ];
    let rows: Vec<Value> = ROWS
        .iter()
        .map(|(key, label, flag, off)| {
            let value = match *key {
                "mode" => match p["operationMode"].as_str() {
                    Some("read_only") => "読み取り専用 / read only".to_owned(),
                    Some("standard") => "標準 / standard".to_owned(),
                    Some("ask") => "都度承認 / ask each time".to_owned(),
                    Some("all") => "すべて許可 / all operations".to_owned(),
                    _ => "unknown".to_owned(),
                },
                "origins" if truthy(&p["allowAllBrowserOrigins"]) => {
                    "すべてのURL / all URLs".to_owned()
                }
                "origins" => origins.map_or_else(
                    || (*off).to_owned(),
                    |list| list.iter().map(display).collect::<Vec<_>>().join(", "),
                ),
                "app" if truthy(&p["allowAllApplications"]) => {
                    "すべてのアプリ / all apps".to_owned()
                }
                "app" if truthy(&p["desktopAppId"]) => display(&p["desktopAppId"]),
                "app" => (*off).to_owned(),
                _ if truthy(&p[*flag]) => "有効 / on".to_owned(),
                _ => (*off).to_owned(),
            };
            let asked = !flag.is_empty() && requested[*flag] == true && p[*flag] != true;
            let value = format!("{value}{}", if asked { REQUESTED } else { "" });
            json!({
                "key": key,
                "cells": [
                    cell("span", "perm-label", loc(label)),
                    cell("span", "perm-value", loc(&value)),
                ],
            })
        })
        .collect();
    ops.set("permissions", "rows", rows);
    let granted = truthy(&p["allowAllBrowserOrigins"])
        || truthy(&p["allowAllApplications"])
        || origins.is_some()
        || truthy(&p["desktopAppId"]);
    let mut hint = vec![loc(if granted {
        "許可された範囲のみ利用できます。 / Only granted scopes are usable."
    } else {
        "MCP を有効にしても権限は付きません。 / Enabling MCP alone grants nothing."
    })];
    for reason in p["reasons"].as_array().into_iter().flatten() {
        hint.push(loc(&display(reason)));
    }
    ops.text("permissions-hint", hint.join(" "));
}

#[cfg(test)]
mod tests;
