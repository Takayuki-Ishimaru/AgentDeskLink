//! The display contracts of the settings panel, checked on the render
//! instructions. They replace the 45 tests of
//! `tests/extension/webview.test.cjs`; each test names the one it replaces.
//!
//! `Page` applies instructions the way `media/settings.js` does (the real
//! script is exercised in Chromium by `tests/panel_webview.rs`), so a test
//! reads like the old ones: deliver a state, look at an element.

use super::*;
use std::collections::BTreeSet;

const NOW: i64 = 1_800_000_000_000;

#[derive(Clone, Debug, Default)]
struct Element {
    text: Option<String>,
    hidden: Option<bool>,
    disabled: Option<bool>,
    busy: Option<bool>,
    checked: Option<bool>,
    open: Option<bool>,
    value: String,
    attrs: BTreeMap<String, String>,
    rows: Vec<Value>,
}

/// A model of the webview: the elements the instructions touched.
struct Page {
    presenter: Presenter,
    state: Value,
    now: i64,
    elements: BTreeMap<String, Element>,
    applied: BTreeSet<u64>,
    dirty: BTreeSet<String>,
    lang: String,
    persisted: Value,
    focused: Vec<String>,
    last: Value,
}

fn group(id: &str) -> String {
    match id {
        "desktop-app-id" | "desktop-app-path" => "desktop".to_owned(),
        other => other.to_owned(),
    }
}

impl Page {
    fn new(language: &str) -> Self {
        Self::with_saved(language, json!(null))
    }

    /// A webview whose `vscode.getState()` returns `saved`.
    fn with_saved(language: &str, saved: Value) -> Self {
        let mut presenter = Presenter::new(language, 1_000);
        presenter.set_localized(&markup_of(language)["localized"]);
        presenter.ready(&saved);
        Self {
            presenter,
            state: json!({}),
            now: NOW,
            elements: BTreeMap::new(),
            applied: BTreeSet::new(),
            dirty: BTreeSet::new(),
            lang: String::new(),
            persisted: saved,
            focused: Vec::new(),
            last: Value::Null,
        }
    }

    /// Delivers a (partial) host state: `settings` and `busy` are merged
    /// member by member, every other part replaces the earlier one.
    fn state(&mut self, partial: Value) -> &mut Self {
        for (key, value) in partial.as_object().unwrap() {
            if matches!(key.as_str(), "settings" | "busy") && self.state[key].is_object() {
                for (member, value) in value.as_object().unwrap() {
                    self.state[key][member] = value.clone();
                }
            } else {
                self.state[key] = value.clone();
            }
        }
        self.render()
    }

    fn render(&mut self) -> &mut Self {
        let message = self.presenter.render(&self.state, self.now);
        self.apply(&message);
        self.last = message;
        self
    }

    /// What `media/settings.js` does with one render.
    fn apply(&mut self, message: &Value) {
        assert_eq!(message["type"], "render");
        self.lang = message["lang"].as_str().unwrap().to_owned();
        let ops: Vec<&Value> = message["ops"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|op| {
                op["rev"]
                    .as_u64()
                    .is_none_or(|rev| !self.applied.contains(&rev))
            })
            .collect();
        for key in self.dirty.clone() {
            let saved: Vec<&&Value> = ops
                .iter()
                .filter(|op| {
                    op.get("value").is_some()
                        && op.get("rev").is_none()
                        && group(op["id"].as_str().unwrap()) == key
                })
                .collect();
            if !saved.is_empty()
                && saved
                    .iter()
                    .all(|op| self.element(op["id"].as_str().unwrap()).value.trim() == op["value"])
            {
                self.dirty.remove(&key);
            }
        }
        for op in ops {
            let id = op["id"].as_str().unwrap().to_owned();
            let rev = op["rev"].as_u64();
            if let Some(rev) = rev {
                self.applied.insert(rev);
            }
            let dirty = self.dirty.contains(&group(&id));
            let element = self.elements.entry(id.clone()).or_default();
            for (field, value) in op.as_object().unwrap() {
                match field.as_str() {
                    "text" => element.text = Some(value.as_str().unwrap().to_owned()),
                    "hidden" => element.hidden = value.as_bool(),
                    "disabled" => element.disabled = value.as_bool(),
                    "busy" => element.busy = value.as_bool(),
                    "checked" => element.checked = value.as_bool(),
                    "open" => element.open = value.as_bool(),
                    "rows" => element.rows = value.as_array().unwrap().clone(),
                    "attrs" => {
                        for (name, value) in value.as_object().unwrap() {
                            assert!(
                                ["aria-label", "title", "placeholder", "data-done"]
                                    .contains(&name.as_str()),
                                "{name} is not an attribute the script sets"
                            );
                            match value.as_str() {
                                Some(value) => element.attrs.insert(name.clone(), value.to_owned()),
                                None => element.attrs.remove(name),
                            };
                        }
                    }
                    "focus" => self.focused.push(id.clone()),
                    "value" | "id" | "rev" | "if" | "keep" => {}
                    other => panic!("unknown instruction field {other}"),
                }
            }
            if let Some(value) = op.get("value") {
                let value = value.as_str().expect("values are strings");
                match rev {
                    None if !dirty => element.value = value.to_owned(),
                    None => {}
                    Some(_) => {
                        if op
                            .get("if")
                            .is_none_or(|wanted| element.value.trim() == *wanted)
                        {
                            element.value = value.to_owned();
                        }
                        if op["keep"] == true {
                            self.dirty.insert(group(&id));
                        } else {
                            self.dirty.remove(&group(&id));
                        }
                    }
                }
            }
        }
        if let Some(persist) = message["persist"].as_object() {
            if !self.persisted.is_object() {
                self.persisted = json!({});
            }
            for (key, value) in persist {
                self.persisted[key] = value.clone();
            }
        }
    }

    fn element(&self, id: &str) -> Element {
        self.elements.get(id).cloned().unwrap_or_default()
    }
    fn text(&self, id: &str) -> String {
        self.element(id).text.unwrap_or_default()
    }
    fn hidden(&self, id: &str) -> Option<bool> {
        self.element(id).hidden
    }
    fn disabled(&self, id: &str) -> bool {
        self.element(id).disabled == Some(true)
    }
    fn checked(&self, id: &str) -> Option<bool> {
        self.element(id).checked
    }
    fn open(&self, id: &str) -> bool {
        self.element(id).open == Some(true)
    }
    fn value(&self, id: &str) -> String {
        self.element(id).value
    }
    fn rows(&self, id: &str) -> Vec<Value> {
        self.element(id).rows
    }
    /// The text of one cell of a keyed list.
    fn cell(&self, id: &str, row: usize, cell: usize) -> String {
        self.rows(id)[row]["cells"][cell]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    /// The user types into a field (the script marks it as being edited).
    fn type_into(&mut self, id: &str, text: &str) {
        self.elements.entry(id.to_owned()).or_default().value = text.to_owned();
        self.dirty.insert(group(id));
    }
    /// The user closes a group.
    fn close(&mut self, id: &str) {
        self.elements.entry(id.to_owned()).or_default().open = Some(false);
    }
    fn language(&mut self, code: &str) -> &mut Self {
        self.presenter.set_language(code);
        self.render()
    }
    fn origin_input(&mut self, text: &str) -> &mut Self {
        self.type_into("origin-input", text);
        self.presenter.origin_input(text);
        self.render()
    }
}

fn markup_of(language: &str) -> Value {
    core::call(
        Operation::PanelMarkup,
        &json!({
            "language": language,
            "native": true,
            "platform": "win32",
            "cspSource": "vscode-webview:",
            "nonce": "XtmNlwCS3CbDYJKryD41aQ==",
            "stylesheet": "media/settings.css",
            "script": "media/settings.js",
            "brand": "media/brand-mark.png",
            "localized": true,
        }),
    )
    .unwrap()
}

fn html(language: &str) -> String {
    markup_of(language)["html"].as_str().unwrap().to_owned()
}

/// The start tag of the element with this id.
fn tag<'a>(html: &'a str, id: &str) -> &'a str {
    let at = html
        .find(&format!("id=\"{id}\""))
        .unwrap_or_else(|| panic!("no element {id}"));
    let start = html[..at].rfind('<').unwrap();
    let end = at + html[at..].find('>').unwrap();
    &html[start..=end]
}

/// What the script sends for the element: `(type, own field, other fields)`.
fn wiring(html: &str, id: &str) -> (String, String, String) {
    let tag = tag(html, id);
    let attribute = |name: &str| {
        tag.split_once(&format!(" {name}=\""))
            .map(|(_, rest)| rest[..rest.find('"').unwrap()].to_owned())
            .unwrap_or_default()
    };
    (
        attribute("data-adl-action"),
        attribute("data-adl-field"),
        attribute("data-adl-with"),
    )
}

/// A complete host state the way the panel publishes it; `over` changes the
/// interesting parts (the old `hostState()`).
#[derive(Clone)]
struct Host {
    enabled: bool,
    origins: Vec<&'static str>,
    mode: &'static str,
    effective_mode: Option<&'static str>,
    effective_origins: Option<Vec<&'static str>>,
    desktop_app_id: &'static str,
    flags: Value,
    stopped: bool,
    trusted: bool,
    mcp_error: Option<&'static str>,
    reasons: Vec<&'static str>,
    status: Value,
    settings: Value,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            enabled: true,
            origins: vec!["https://example.com"],
            mode: "read_only",
            effective_mode: None,
            effective_origins: None,
            desktop_app_id: "",
            flags: json!({}),
            stopped: false,
            trusted: true,
            mcp_error: None,
            reasons: Vec::new(),
            status: json!({}),
            settings: json!({}),
        }
    }
}

impl Host {
    fn state(&self) -> Value {
        let effective_mode = self.effective_mode.unwrap_or(self.mode);
        let mut effective = json!({
            "browserOrigins": self.effective_origins.clone().unwrap_or_else(|| self.origins.clone()),
            "desktopAppId": self.desktop_app_id,
            "allowAllOperations": effective_mode == "all",
            "operationMode": effective_mode,
            "allowPhysicalInput": false,
            "allowUnredactedImages": false,
            "allowLoopback": false,
            "allowPrivateNetwork": false,
            "allowPersonalData": false,
            "reasons": self.reasons,
        });
        for (key, value) in self.flags.as_object().unwrap() {
            effective[key] = value.clone();
        }
        let mut settings = json!({
            "enabled": self.enabled,
            "browserOrigins": self.origins,
            "operationMode": self.mode,
            "desktopAppId": self.desktop_app_id,
        });
        for (key, value) in self.settings.as_object().unwrap() {
            settings[key] = value.clone();
        }
        let mut status =
            json!({ "mcpError": self.mcp_error, "runtimeError": "", "desktopError": "" });
        for (key, value) in self.status.as_object().unwrap() {
            status[key] = value.clone();
        }
        json!({
            "trusted": self.trusted,
            "hasFolder": true,
            "stopped": self.stopped,
            "busy": {},
            "settings": settings,
            "permissions": { "requested": { "operationMode": self.mode }, "effective": effective },
            "status": status,
        })
    }
}

/// A page that received exactly this host state.
fn shown(language: &str, host: Host) -> Page {
    let mut page = Page::new(language);
    page.state = host.state();
    page.render();
    page
}

fn show(page: &mut Page, host: Host) {
    let grants = page.state["grants"].clone();
    page.state = host.state();
    if !grants.is_null() {
        page.state["grants"] = grants;
    }
    page.render();
}

fn summary(page: &Page) -> String {
    page.text("ai-summary")
}

const HOSTILE: &str = "<img src=x onerror=alert(1)>";

// ---- Settings, locks and lists ----

/// Replaces: 'the native tier selector shows the saved tier independently of
/// current enforcement'. The second half of the old test (the selector of the
/// compatibility profile follows an effective "all") has no successor: the
/// sidecar only renders the native profile.
#[test]
fn the_tier_selector_shows_the_saved_tier_independently_of_current_enforcement() {
    let mut page = Page::new("en");
    page.state(json!({
        "settings": {"operationMode": "standard", "allowAllOperations": true},
        "permissions": {"nativeControls": {"selectedMode": "ask"}, "effective": {"operationMode": "ask"}},
    }));
    assert_eq!(page.value("operation-mode"), "ask");
    page.state(json!({
        "settings": {"operationMode": "ask"},
        "permissions": {"nativeControls": {"selectedMode": "ask"}, "effective": {"operationMode": "read_only"}},
    }));
    assert_eq!(page.value("operation-mode"), "ask");
    assert_eq!(
        wiring(&html("en"), "operation-mode"),
        ("setOperationMode".into(), "mode".into(), String::new())
    );
    // Without the host's projection the selector falls back to read only.
    let mut bare = Page::new("en");
    bare.state(json!({"settings": {"operationMode": "standard"}}));
    assert_eq!(bare.value("operation-mode"), "read_only");
}

/// Replaces: 'the native window-image option obeys host eligibility, saved
/// value and busy state'.
#[test]
fn the_window_image_option_obeys_host_eligibility_saved_value_and_busy_state() {
    let mut page = Page::new("en");
    let mut update = |editable: bool, saved: bool, busy: bool| {
        page.state(json!({
            "trusted": true, "hasFolder": true, "busy": {"desktop": busy},
            "settings": {"allowUnredactedImages": saved},
            "permissions": {"nativeControls": {"windowImagesEditable": editable}},
        }));
        (
            page.disabled("allow-unredacted-images"),
            page.checked("allow-unredacted-images"),
        )
    };
    assert_eq!(update(false, false, false), (true, Some(false)));
    assert_eq!(update(true, false, false), (false, Some(false)));
    assert_eq!(update(true, true, true), (true, Some(true)));
    assert_eq!(update(true, true, false), (false, Some(true)));
    assert_eq!(
        wiring(&html("en"), "allow-unredacted-images"),
        (
            "setAllowUnredactedImages".into(),
            "enabled".into(),
            String::new()
        )
    );
}

/// Replaces: 'permission summary separates target, physical and image grants
/// and displays values as text'.
#[test]
fn the_permission_list_separates_target_physical_and_image_grants_as_text() {
    let mut page = Page::new("ja");
    page.state(json!({"permissions": {
        "browserOrigins": [], "desktopAppId": "", "allowAllOperations": false,
        "allowPhysicalInput": false, "allowUnredactedImages": false,
        "allowLoopback": false, "allowPrivateNetwork": false,
    }}));
    assert_eq!(page.rows("permissions").len(), 8);
    assert_eq!(page.cell("permissions", 0, 1), "なし");
    assert_eq!(
        page.text("permissions-hint"),
        "MCP を有効にしても権限は付きません。"
    );
    page.state(json!({"permissions": {
        "browserOrigins": [HOSTILE], "desktopAppId": "test.app", "allowAllOperations": true,
        "allowPhysicalInput": false, "allowUnredactedImages": true,
        "allowLoopback": false, "allowPrivateNetwork": false,
    }}));
    assert_eq!(page.cell("permissions", 0, 1), HOSTILE);
    assert_eq!(page.cell("permissions", 1, 1), "test.app");
    assert_eq!(page.cell("permissions", 2, 1), "有効");
    assert_eq!(page.cell("permissions", 3, 1), "オフ");
    assert_eq!(page.cell("permissions", 4, 1), "有効");
    // Every cell is a span that only ever gets text.
    for row in page.rows("permissions") {
        for cell in row["cells"].as_array().unwrap() {
            assert_eq!(cell["tag"], "span");
        }
    }
}

/// Replaces: 'language switch selects the host language, translates dynamic
/// text, and posts no host message'. Contract change (design 4.1): the switch
/// is a presentation message to the host, which renders again; that it
/// changes no setting is checked in `panel::tests`.
#[test]
fn the_language_switch_starts_from_the_host_language_and_translates_dynamic_text() {
    let mut page = Page::new("ja");
    page.state(json!({"status": {"mcp": "MCP は無効です。 / MCP is disabled."}}));
    assert_eq!(page.value("ui-language"), "ja");
    assert_eq!(page.lang, "ja");
    assert_eq!(page.text("mcp-status"), "MCP は無効です。");
    page.language("en");
    assert_eq!(page.lang, "en");
    assert_eq!(page.value("ui-language"), "en");
    assert_eq!(page.text("mcp-status"), "MCP is disabled.");
    assert_eq!(
        wiring(&html("ja"), "ui-language"),
        ("ui.language".into(), "language".into(), String::new())
    );
    let mut english = Page::new("en-US");
    english.render();
    assert_eq!(
        english.value("ui-language"),
        "en",
        "a non-Japanese host language starts in English"
    );
    let mut japanese = Page::new("ja-JP");
    japanese.render();
    assert_eq!(japanese.value("ui-language"), "ja");
    // Static labels and option texts written as "ja / en" follow the switch.
    assert_eq!(page.text("operation-mode-standard"), "Standard");
    assert_eq!(
        page.element("setup-dismiss").attrs["aria-label"],
        "Dismiss the setup steps"
    );
    page.language("ja");
    assert_eq!(page.text("operation-mode-standard"), "標準");
    assert_eq!(
        page.element("emergency-stop").attrs["title"],
        "実行中の操作をただちに停止します"
    );
}

fn two_clients() -> Value {
    json!({"busy": false, "error": "", "rows": [
        {"name": "Claude", "detected": true, "status": "enabled"},
        {"name": "Cursor", "detected": true, "status": "disabled"},
    ]})
}

/// Replaces: 'client counts stay in one language after a local language
/// switch'.
#[test]
fn client_counts_stay_in_one_language_after_a_language_switch() {
    let mut page = Page::new("ja");
    page.state(json!({"clients": two_clients()}));
    assert_eq!(page.text("clients-status"), "2 件を検出 1 件に登録済み");
    page.language("en");
    assert_eq!(page.text("clients-status"), "2 detected 1 configured");
    let mut busy = two_clients();
    busy["busy"] = json!(true);
    busy["rows"] = json!([]);
    page.state(json!({"clients": busy}));
    assert_eq!(page.text("clients-status"), "Updating AI clients…");
    assert_eq!(
        page.text("clients-state"),
        "1 configured",
        "the heading keeps the last count while an update runs"
    );
    assert!(page.disabled("clients-enable"));
    assert!(page.disabled("clients-refresh"));
    assert!(!page.disabled("clients-disable"));
    page.state(json!({"clients": two_clients(), "busy": {"clients": false}}));
    assert!(!page.disabled("clients-enable"));
    assert!(!page.disabled("clients-refresh"));
}

/// Replaces: 'browser origins can be added and removed using text-only rows'.
#[test]
fn browser_origins_are_listed_as_text_rows_with_a_remove_button_each() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": true, "hasFolder": true,
        "settings": {"browserOrigins": ["https://example.com", HOSTILE]}}));
    let rows = page.rows("origins-list");
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]["cells"][0],
        json!({"tag": "span", "text": "https://example.com"})
    );
    assert_eq!(rows[1]["cells"][0]["text"], HOSTILE);
    let remove = &rows[0]["cells"][1];
    assert_eq!(remove["tag"], "button");
    assert_eq!(remove["text"], "削除");
    assert_eq!(remove["action"], "removeBrowserOrigin");
    assert_eq!(remove["send"], json!({"origin": "https://example.com"}));
    assert_eq!(remove["attrs"]["aria-label"], "許可元を削除");
    page.language("en");
    assert_eq!(
        page.rows("origins-list")[0]["cells"][1]["attrs"]["aria-label"],
        "Remove origin https://example.com"
    );
    // Adding sends the typed text; the host builds the list (panel::tests).
    assert_eq!(
        wiring(&html("ja"), "origin-add"),
        (
            "addBrowserOrigin".into(),
            String::new(),
            "origin-input".into()
        )
    );
    assert!(tag(&html("ja"), "origin-input").contains("data-adl-field=\"origin\""));
    assert!(tag(&html("ja"), "origin-input").contains("data-adl-enter=\"origin-add\""));
    // A repeated origin still gets a key of its own.
    page.state(json!({"settings": {"browserOrigins": ["https://a.example", "https://a.example"]}}));
    let keys: Vec<Value> = page
        .rows("origins-list")
        .iter()
        .map(|row| row["key"].clone())
        .collect();
    assert_eq!(
        keys,
        [json!("https://a.example"), json!("https://a.example#2")]
    );
}

/// Replaces: 'loopback input only suggests an explicit grant and grant
/// controls stay workspace locked'. Contract change (design 4.1): the typed
/// text reaches the host as `ui.originInput`, and the host renders the hint.
#[test]
fn a_typed_loopback_origin_only_suggests_the_grant_and_grant_controls_stay_workspace_locked() {
    let mut page = Page::new("ja");
    let grants =
        json!({"allowLoopback": false, "allowPrivateNetwork": false, "allowPersonalData": false});
    page.state(json!({"trusted": true, "hasFolder": true, "settings": grants}));
    for (typed, hidden) in [
        ("http://localhost:3000", false),
        ("http://127.0.0.1:3000/", false),
        ("http://[::1]:3000", false),
        ("  http://LOCALHOST:3000  ", false),
        ("http://localhost:3000/path", true),
        ("http://localhost:3000?x", true),
        ("http://user@localhost:3000", true),
        ("ftp://localhost", true),
        ("https://example.com", true),
        ("", true),
    ] {
        page.origin_input(typed);
        assert_eq!(page.hidden("loopback-suggestion"), Some(hidden), "{typed}");
        assert_eq!(
            page.checked("allow-loopback"),
            Some(false),
            "a suggestion never grants loopback"
        );
        assert_eq!(
            page.value("origin-input"),
            typed,
            "typed text is left alone"
        );
    }
    assert!(tag(&html("ja"), "origin-input").contains("data-adl-input=\"ui.originInput\""));
    assert_eq!(
        wiring(&html("ja"), "allow-loopback"),
        ("setAllowLoopback".into(), "enabled".into(), String::new())
    );
    page.state(json!({"trusted": false, "hasFolder": true, "settings": grants}));
    for id in [
        "allow-loopback",
        "allow-private-network",
        "allow-personal-data",
        "allow-all-browser-origins",
        "origin-add",
        "origin-input",
    ] {
        assert!(page.disabled(id), "{id}");
    }
}

/// Replaces: 'resource origins use a separate text-only list and a distinct
/// message'.
#[test]
fn resource_origins_use_a_separate_list_and_distinct_messages() {
    let mut page = Page::new("en");
    page.state(json!({"trusted": true, "hasFolder": true,
        "settings": {"browserOrigins": [], "browserResourceOrigins": ["https://cdn.example"]}}));
    assert!(page.rows("origins-list").is_empty());
    assert_eq!(
        page.cell("resource-origins-list", 0, 0),
        "https://cdn.example"
    );
    let remove = &page.rows("resource-origins-list")[0]["cells"][1];
    assert_eq!(remove["action"], "removeBrowserResourceOrigin");
    assert_eq!(
        remove["attrs"]["aria-label"],
        "Remove resource origin https://cdn.example"
    );
    assert_eq!(
        wiring(&html("en"), "resource-origin-add"),
        (
            "addBrowserResourceOrigin".into(),
            String::new(),
            "resource-origin-input".into()
        )
    );
}

/// Replaces: 'session idle timeout control sends whole minutes and stays
/// locked without trust'.
#[test]
fn the_idle_timeout_shows_the_saved_minutes_and_stays_locked_without_trust() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": true, "hasFolder": true, "settings": {"sessionIdleMinutes": 15}}));
    assert_eq!(page.value("session-idle-minutes"), "15");
    assert!(!page.disabled("session-idle-minutes"));
    assert_eq!(
        wiring(&html("ja"), "session-idle-minutes"),
        (
            "setSessionIdleMinutes".into(),
            "minutes".into(),
            String::new()
        )
    );
    assert!(tag(&html("ja"), "session-idle-minutes").contains("type=\"number\""));
    page.state(json!({"trusted": false, "hasFolder": true}));
    assert!(page.disabled("session-idle-minutes"));
}

/// Replaces: 'headless and public proxy controls keep their runtime values
/// in the webview only'.
#[test]
fn headless_and_proxy_controls_mirror_the_saved_runtime_values() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": true, "hasFolder": true,
        "settings": {"browserHeadless": true, "browserProxyServer": "", "sessionIdleMinutes": 15}}));
    assert_eq!(page.checked("browser-headless"), Some(true));
    assert_eq!(page.value("browser-proxy-server"), "");
    assert_eq!(
        page.text("session-idle-effective"),
        "有効値: 15 分、ヘッドレス、プロキシ: なし"
    );
    let html = html("ja");
    assert_eq!(
        wiring(&html, "browser-headless"),
        ("setBrowserHeadless".into(), "enabled".into(), String::new())
    );
    assert_eq!(
        wiring(&html, "browser-proxy-server"),
        (
            "setBrowserProxyServer".into(),
            "proxy".into(),
            String::new()
        )
    );
    page.state(json!({"settings": {"browserHeadless": false, "browserProxyServer": "https://proxy.example:8443"}}));
    assert_eq!(
        page.value("browser-proxy-server"),
        "https://proxy.example:8443"
    );
    assert_eq!(
        page.text("session-idle-effective"),
        "有効値: 15 分、画面あり、プロキシ: https://proxy.example:8443"
    );
    page.state(json!({"trusted": false, "hasFolder": true}));
    assert!(page.disabled("browser-headless"));
    assert!(page.disabled("browser-proxy-server"));
}

/// Replaces: 'webview synchronizes saved toggles and locks only workspace
/// settings without trust'.
#[test]
fn saved_toggles_are_mirrored_and_only_workspace_settings_lock_without_trust() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": false, "hasFolder": true,
        "settings": {"enabled": false, "autoUpdate": true, "checkForUpdates": true}}));
    assert!(page.disabled("enabled"));
    assert!(!page.disabled("auto-update"));
    assert!(!page.disabled("check-updates"));
    assert_eq!(page.checked("auto-update"), Some(true));
    assert_eq!(
        page.text("enabled-hint"),
        "信頼済みワークスペースで利用できます。"
    );
    page.state(json!({"trusted": true, "hasFolder": true, "settings": {"enabled": false}}));
    assert!(!page.disabled("enabled"));
    assert_eq!(
        page.text("enabled-hint"),
        "変更はこのワークスペースに保存されます。"
    );
    // While the host saves, the control is busy and shows the saved value;
    // after a failed save that is still the old one.
    page.state(json!({"busy": {"enabled": true}}));
    assert!(page.disabled("enabled"));
    assert_eq!(page.element("enabled").busy, Some(true));
    page.state(json!({"busy": {"enabled": false}, "settings": {"enabled": false}}));
    assert!(!page.disabled("enabled"));
    assert_eq!(
        page.checked("enabled"),
        Some(false),
        "a failed save restores the saved state"
    );
    page.state(json!({"trusted": true, "hasFolder": false}));
    assert!(
        page.disabled("enabled"),
        "no folder locks workspace settings too"
    );
    let html = html("ja");
    assert_eq!(wiring(&html, "enabled").0, "setEnabled");
    assert_eq!(wiring(&html, "auto-update").0, "setAutoUpdate");
    assert_eq!(wiring(&html, "check-updates").0, "setCheckForUpdates");
}

/// Replaces: 'manual update button becomes usable again after the host
/// finishes a check'.
#[test]
fn the_check_now_button_is_busy_during_a_check_and_usable_again_after_it() {
    let mut page = Page::new("ja");
    page.state(json!({"busy": {"checkNow": true}}));
    assert!(page.disabled("check-now"));
    assert_eq!(page.element("check-now").busy, Some(true));
    page.state(
        json!({"busy": {"checkNow": false}, "status": {"update": "最新のバージョンです。"}}),
    );
    assert!(!page.disabled("check-now"));
    assert_eq!(page.text("update-status"), "最新のバージョンです。");
    assert_eq!(wiring(&html("ja"), "check-now").0, "checkForUpdates");
}

/// Every element an instruction of this render names.
fn touched(message: &Value) -> BTreeSet<String> {
    message["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| op["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Replaces: 'removed update source controls post nothing and errors are
/// displayed as text'.
#[test]
fn removed_update_source_controls_do_not_exist_and_errors_are_text() {
    let mut page = Page::new("ja");
    page.state(json!({
        "settings": {"updateManifestUrl": "https://saved.example/update.json"},
        "status": {"mcpError": HOSTILE},
    }));
    let html = html("ja");
    for id in ["manifest-url", "manifest-save"] {
        assert!(!html.contains(&format!("id=\"{id}\"")), "{id}");
        assert!(!touched(&page.last).contains(id), "{id}");
    }
    assert!(
        !page.last.to_string().contains("saved.example"),
        "legacy source state is ignored"
    );
    assert_eq!(page.text("mcp-error"), HOSTILE);
}

/// Replaces: 'removed node and policy controls post no webview messages'.
#[test]
fn removed_node_and_policy_controls_do_not_exist() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": true, "hasFolder": true, "settings": {"enabled": false}}));
    let html = html("ja");
    for id in [
        "node-path",
        "node-save",
        "config-path",
        "config-save",
        "config-select",
        "config-open",
    ] {
        assert!(!html.contains(&format!("id=\"{id}\"")), "{id}");
        assert!(!touched(&page.last).contains(id), "{id}");
    }
    // Every instruction names an element of the markup.
    for id in touched(&page.last) {
        assert!(
            html.contains(&format!("id=\"{id}\"")),
            "{id} exists in the markup"
        );
    }
}

/// Replaces: 'emergency stop posts immediately and stays enabled despite
/// trust lock and unrelated busy flags'.
#[test]
fn the_emergency_stop_is_never_disabled() {
    let mut page = Page::new("ja");
    page.state(
        json!({"trusted": false, "hasFolder": false, "stopped": false,
        "busy": {"enabled": true, "check": true, "checkNow": true, "stop": true}}),
    );
    let ops = page.last["ops"].as_array().unwrap();
    for op in ops.iter().filter(|op| op["id"] == "emergency-stop") {
        assert!(
            op.get("disabled").is_none(),
            "no instruction ever disables the stop: {op}"
        );
        assert!(op.get("hidden").is_none());
    }
    assert!(!page.disabled("emergency-stop"));
    assert_eq!(
        wiring(&html("ja"), "emergency-stop"),
        ("emergencyStop".into(), String::new(), String::new())
    );
}

/// Replaces: 'resume button appears only while stopped and posts
/// resumeOperations'.
#[test]
fn the_resume_button_appears_only_while_stopped() {
    let mut page = Page::new("ja");
    page.state(json!({"stopped": false}));
    assert_eq!(page.hidden("resume-operations"), Some(true));
    assert_eq!(page.hidden("stopped-status"), Some(true));
    page.state(json!({"stopped": true}));
    assert_eq!(page.hidden("resume-operations"), Some(false));
    assert_eq!(page.hidden("stopped-status"), Some(false));
    page.state(json!({"stopped": true, "busy": {"resume": true}}));
    assert!(
        page.disabled("resume-operations"),
        "busy until the host answers"
    );
    page.state(json!({"stopped": true, "busy": {"resume": false}}));
    assert!(!page.disabled("resume-operations"));
    page.state(json!({"stopped": false, "busy": {"resume": false}}));
    assert_eq!(page.hidden("resume-operations"), Some(true));
    assert_eq!(page.hidden("stopped-status"), Some(true));
    assert_eq!(
        wiring(&html("ja"), "resume-operations").0,
        "resumeOperations"
    );
}

/// Replaces: 'emergency stop remains clickable while stop itself is busy;
/// hidden controls stay hidden'.
#[test]
fn the_emergency_stop_stays_clickable_while_it_runs_and_hidden_means_hidden() {
    let mut page = Page::new("ja");
    page.state(json!({"stopped": false, "busy": {"stop": true}}));
    assert!(!page.disabled("emergency-stop"));
    assert_eq!(page.element("emergency-stop").busy, Some(true));
    let css = include_str!("../../../../../media/settings.css");
    let rule = regex::Regex::new(r"\[hidden\]\s*\{[^}]*display\s*:\s*none\s*!important").unwrap();
    assert!(rule.is_match(css));
}

/// Replaces: 'bulk client controls show detection and per-client errors as
/// text, and disabling stays available'.
#[test]
fn client_rows_and_errors_are_text_and_disabling_stays_available() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": false, "hasFolder": false, "busy": {"clients": true},
        "clients": {"busy": true, "error": "", "rows": [
            {"id": "claude-code", "name": "Claude Code", "detected": true, "status": "enabled", "message": ""},
            {"id": "cursor", "name": "Cursor", "detected": false, "status": "not-detected", "message": ""},
            {"id": "codex", "name": "Codex", "detected": true, "status": "conflict", "message": HOSTILE},
        ]}}));
    let rows = page.rows("clients-list");
    assert_eq!(rows.len(), 3);
    assert_eq!(page.cell("clients-list", 0, 0), "Claude Code");
    assert_eq!(page.cell("clients-list", 0, 1), "登録済み");
    assert_eq!(page.cell("clients-list", 1, 1), "未検出");
    assert_eq!(rows[2]["attrs"]["title"], HOSTILE);
    assert_eq!(rows[0]["attrs"]["title"], Value::Null);
    assert_eq!(page.text("clients-error"), format!("Codex: {HOSTILE}"));
    assert!(page.disabled("clients-enable"));
    assert!(!page.disabled("clients-disable"));
    page.state(
        json!({"trusted": true, "hasFolder": true, "busy": {"clients": false},
        "clients": {"busy": false, "error": "", "rows": []}}),
    );
    assert!(!page.disabled("clients-enable"));
    page.state(json!({"trusted": false}));
    assert!(
        page.disabled("clients-enable"),
        "enabling shares workspace permissions"
    );
    assert!(!page.disabled("clients-refresh"));
    let html = html("ja");
    assert_eq!(wiring(&html, "clients-enable").0, "enableAllClients");
    assert_eq!(wiring(&html, "clients-disable").0, "disableAllClients");
    assert_eq!(wiring(&html, "clients-refresh").0, "refreshClients");
}

/// Replaces: 'permission summary renders effective physical denial and
/// missing prerequisites as safe text'.
#[test]
fn an_effective_physical_denial_and_its_reasons_are_shown_as_text() {
    let mut page = Page::new("ja");
    let reason = "画像許可が必要 <img src=x onerror=alert(1)>";
    page.state(json!({"permissions": {
        "requested": {"allowPhysicalInput": true},
        "effective": {
            "browserOrigins": [], "desktopAppId": "", "allowAllOperations": false,
            "allowPhysicalInput": false, "allowUnredactedImages": false,
            "allowLoopback": false, "allowPrivateNetwork": false, "reasons": [reason],
        },
    }}));
    assert_eq!(page.cell("permissions", 3, 1), "オフ（要求 on）");
    assert!(page.text("permissions-hint").ends_with(reason));
    page.language("en");
    assert_eq!(page.cell("permissions", 3, 1), "off (requested on)");
    assert_eq!(page.cell("permissions", 3, 0), "Physical input");
    assert_eq!(page.cell("permissions", 7, 1), "unknown");
}

/// Replaces: 'a successful origin add clears the input and a rejected add
/// keeps it for correction'.
#[test]
fn a_successful_origin_add_clears_the_input_and_a_rejected_add_keeps_it() {
    let mut page = Page::new("ja");
    page.state(
        json!({"trusted": true, "hasFolder": true, "busy": {"origins": false},
        "settings": {"browserOrigins": [], "browserResourceOrigins": []}}),
    );
    let add = |page: &mut Page, kind: OriginKind, id: &str, typed: &str| {
        page.type_into(id, typed);
        page.presenter.adding(kind, typed.trim());
    };
    add(
        &mut page,
        OriginKind::Navigation,
        "origin-input",
        "https://New.example/",
    );
    page.state(json!({"busy": {"origins": true}, "settings": {"browserOrigins": []}}));
    assert_eq!(
        page.value("origin-input"),
        "https://New.example/",
        "the text stays while the host is still saving"
    );
    page.state(json!({"busy": {"origins": false},
        "settings": {"browserOrigins": ["https://new.example"]}}));
    assert_eq!(
        page.value("origin-input"),
        "",
        "the saved origin clears the input"
    );
    add(
        &mut page,
        OriginKind::Navigation,
        "origin-input",
        "https://bad.example/path",
    );
    page.state(json!({"busy": {"origins": false}, "status": {"originsError": "invalid"}}));
    assert_eq!(
        page.value("origin-input"),
        "https://bad.example/path",
        "a rejected value is kept"
    );
    assert_eq!(page.text("origins-error"), "invalid");
    add(
        &mut page,
        OriginKind::Navigation,
        "origin-input",
        "https://new.example/path",
    );
    page.state(json!({"busy": {"origins": false}}));
    assert_eq!(
        page.value("origin-input"),
        "https://new.example/path",
        "an existing origin never makes a path-bearing value look accepted"
    );
    add(
        &mut page,
        OriginKind::Resource,
        "resource-origin-input",
        "https://cdn.example",
    );
    page.state(json!({"busy": {"origins": false},
        "settings": {"browserResourceOrigins": ["https://cdn.example"]}}));
    assert_eq!(page.value("resource-origin-input"), "");
    assert_eq!(page.value("origin-input"), "https://new.example/path");
    // Text typed after the add was sent is not thrown away.
    add(
        &mut page,
        OriginKind::Navigation,
        "origin-input",
        "https://next.example",
    );
    page.type_into("origin-input", "https://next.example/and-more");
    page.state(
        json!({"settings": {"browserOrigins": ["https://new.example", "https://next.example"]}}),
    );
    assert_eq!(page.value("origin-input"), "https://next.example/and-more");
}

/// Replaces: 'loopback and private-network hints disappear once their grant
/// is enabled'.
#[test]
fn loopback_and_private_network_hints_disappear_once_their_grant_is_saved() {
    let mut page = Page::new("ja");
    let grants = |loopback: bool, private: bool| json!({"settings": {"allowLoopback": loopback, "allowPrivateNetwork": private}});
    page.state(json!({"trusted": true, "hasFolder": true}));
    page.state(grants(false, false));
    page.origin_input("http://localhost:3000");
    assert_eq!(page.hidden("loopback-suggestion"), Some(false));
    assert_eq!(page.hidden("private-network-suggestion"), Some(true));
    page.state(grants(true, false));
    assert_eq!(
        page.hidden("loopback-suggestion"),
        Some(true),
        "the saved grant hides the hint"
    );
    page.state(grants(false, false));
    assert_eq!(page.hidden("loopback-suggestion"), Some(false));
    for host in [
        "http://192.168.1.10:8080",
        "https://10.0.0.5",
        "http://172.16.0.1",
        "http://172.31.255.255",
        "http://100.64.0.1",
        "http://[fd12::1]",
        "http://[FC00::1]",
    ] {
        page.origin_input(host);
        assert_eq!(
            page.hidden("private-network-suggestion"),
            Some(false),
            "{host}"
        );
        assert_eq!(page.hidden("loopback-suggestion"), Some(true), "{host}");
    }
    for host in [
        "http://172.32.0.1",
        "http://192.169.0.1",
        "https://example.com",
        "http://192.168.1.10/path",
        "http://8.8.8.8",
        "http://100.128.0.1",
        "http://[fe80::1]",
    ] {
        page.origin_input(host);
        assert_eq!(
            page.hidden("private-network-suggestion"),
            Some(true),
            "{host}"
        );
    }
    page.origin_input("http://192.168.1.10");
    assert_eq!(page.hidden("private-network-suggestion"), Some(false));
    page.state(grants(false, true));
    assert_eq!(page.hidden("private-network-suggestion"), Some(true));
    page.state(grants(false, false));
    assert_eq!(page.hidden("private-network-suggestion"), Some(false));
    assert_eq!(
        wiring(&html("ja"), "allow-private-network").0,
        "setAllowPrivateNetwork"
    );
}

// ---- Desktop application ----

const MAC: &str = "/System/Applications/Calculator.app/Contents/MacOS/Calculator";
const NOTES: &str = "/Applications/Notes.app/Contents/MacOS/Notes";

/// Replaces: 'desktop app inputs, browse and save post only typed values and
/// keep unsaved edits'.
#[test]
fn desktop_fields_show_saved_values_take_a_pick_and_keep_unsaved_edits() {
    let mut page = Page::new("ja");
    page.state(
        json!({"trusted": true, "hasFolder": true, "platform": "darwin", "settings": {
            "desktopAppId": "com.apple.calculator", "desktopAppPath": MAC,
            "allowPhysicalInput": false, "allowUnredactedImages": true,
        }}),
    );
    assert_eq!(page.value("desktop-app-id"), "com.apple.calculator");
    assert_eq!(page.value("desktop-app-path"), MAC);
    assert_eq!(page.checked("allow-physical-input"), Some(false));
    assert_eq!(page.checked("allow-unredacted-images"), Some(true));
    // A picked app fills the fields (and replaces the id on macOS).
    page.presenter.picked(
        NOTES,
        Some("com.apple.Notes"),
        true,
        &["手入力 / <b>x</b>".to_owned()],
    );
    page.render();
    assert_eq!(page.value("desktop-app-id"), "com.apple.Notes");
    assert_eq!(page.value("desktop-app-path"), NOTES);
    assert_eq!(page.text("desktop-notice"), "手入力");
    page.state(
        json!({"settings": {"desktopAppId": "com.apple.calculator", "desktopAppPath": MAC}}),
    );
    assert_eq!(
        page.value("desktop-app-id"),
        "com.apple.Notes",
        "an unsaved pick survives a refresh"
    );
    // The user edits, then saves: the fields keep what was typed while the
    // save runs, and the saved state takes over once it agrees.
    page.type_into("desktop-app-id", " com.apple.Notes ");
    page.type_into("desktop-app-path", &format!(" {NOTES} "));
    page.presenter.desktop_saving();
    page.state(json!({"busy": {"desktop": true}}));
    assert!(page.disabled("desktop-save"), "saving shows busy feedback");
    assert_eq!(page.value("desktop-app-id"), " com.apple.Notes ");
    assert_eq!(
        page.text("desktop-notice"),
        "",
        "the notes of the pick end with the save"
    );
    page.state(json!({"busy": {"desktop": false},
        "settings": {"desktopAppId": "com.apple.Notes", "desktopAppPath": NOTES}}));
    assert!(!page.disabled("desktop-save"));
    page.state(json!({"settings": {"desktopAppId": "other", "desktopAppPath": "/other"}}));
    assert_eq!(
        page.value("desktop-app-id"),
        "other",
        "once saved, state is authoritative again"
    );
    assert_eq!(page.value("desktop-app-path"), "/other");
    // Clear empties both fields at once; they stay empty while the save runs.
    page.presenter.desktop_clearing();
    page.render();
    assert_eq!(page.value("desktop-app-id"), "");
    assert_eq!(page.value("desktop-app-path"), "");
    page.state(json!({"busy": {"desktop": true}}));
    assert_eq!(
        page.value("desktop-app-id"),
        "",
        "the old saved value does not come back"
    );
    page.state(
        json!({"busy": {"desktop": false}, "settings": {"desktopAppId": "", "desktopAppPath": ""}}),
    );
    page.state(json!({"settings": {"desktopAppId": "later", "desktopAppPath": "/later"}}));
    assert_eq!(page.value("desktop-app-id"), "later");
    let html = html("ja");
    assert_eq!(
        wiring(&html, "desktop-browse"),
        ("browseDesktopApp".into(), String::new(), String::new())
    );
    assert_eq!(
        wiring(&html, "desktop-save"),
        (
            "setDesktopApp".into(),
            String::new(),
            "desktop-app-id desktop-app-path".into()
        )
    );
    assert_eq!(wiring(&html, "desktop-clear").0, "clearDesktopApp");
    for (id, field) in [("desktop-app-id", "appId"), ("desktop-app-path", "appPath")] {
        let tag = tag(&html, id);
        assert!(tag.contains(&format!("data-adl-field=\"{field}\"")));
        assert!(tag.contains("data-adl-group=\"desktop\""));
        assert!(
            tag.contains("data-adl-enter=\"desktop-save\""),
            "Enter in a field saves"
        );
    }
}

/// Replaces: 'browse keeps an existing ID on Windows and Linux unless it is
/// empty'.
#[test]
fn a_pick_keeps_an_existing_id_on_windows_and_linux_unless_it_is_empty() {
    let mut page = Page::new("ja");
    page.state(
        json!({"trusted": true, "hasFolder": true, "platform": "win32",
        "settings": {"desktopAppId": "mine", "desktopAppPath": ""}}),
    );
    page.presenter.picked(
        "C:\\Windows\\System32\\charmap.exe",
        Some("charmap"),
        false,
        &[],
    );
    page.render();
    assert_eq!(page.value("desktop-app-id"), "mine");
    assert_eq!(
        page.value("desktop-app-path"),
        "C:\\Windows\\System32\\charmap.exe"
    );
    page.type_into("desktop-app-id", "");
    page.presenter.picked("C:\\x.exe", Some("x"), false, &[]);
    page.render();
    assert_eq!(page.value("desktop-app-id"), "x");
    assert_eq!(page.value("desktop-app-path"), "C:\\x.exe");
    // A pick without an id suggestion leaves the id alone.
    page.presenter.picked("C:\\y.exe", None, false, &[]);
    page.render();
    assert_eq!(page.value("desktop-app-id"), "x");
    assert_eq!(page.value("desktop-app-path"), "C:\\y.exe");
    // A render that is repeated or arrives late does not apply the pick twice.
    page.type_into("desktop-app-path", "C:\\typed.exe");
    page.render();
    assert_eq!(page.value("desktop-app-path"), "C:\\typed.exe");
}

/// Replaces: 'desktop hints explain the ID and path for each operating
/// system'.
#[test]
fn desktop_hints_explain_the_id_and_path_for_each_operating_system() {
    let hint = |language: &str, platform: &str| {
        let mut page = Page::new(language);
        page.state(json!({"platform": platform}));
        page.text("desktop-os-hint")
    };
    let darwin = hint("en", "darwin");
    assert!(darwin.starts_with("macOS: the app ID is the bundle identifier"));
    assert!(darwin.contains("Contents/MacOS/<executable>") && darwin.contains(".app"));
    let windows = hint("en", "win32");
    assert!(windows.contains("label shown to the AI") && windows.contains(".exe"));
    let linux = hint("en", "linux");
    assert!(linux.contains("AT-SPI application name") && linux.contains("absolute path"));
    assert!(hint("en", "freebsd").contains("absolute path"));
    let japanese = hint("ja", "darwin");
    assert!(japanese.contains("Bundle Identifier") && japanese.contains("Contents/MacOS"));
    assert!(!japanese.contains("the app ID is"));
}

/// Replaces: 'physical input and unredacted image toggles post their own
/// messages and stay workspace locked'.
#[test]
fn physical_input_and_image_toggles_are_separate_and_desktop_controls_lock_without_trust() {
    let mut page = Page::new("ja");
    page.state(json!({"trusted": true, "hasFolder": true,
        "settings": {"allowPhysicalInput": false, "allowUnredactedImages": false}}));
    let html = html("ja");
    assert_eq!(
        wiring(&html, "allow-physical-input"),
        (
            "setAllowPhysicalInput".into(),
            "enabled".into(),
            String::new()
        )
    );
    assert_eq!(
        wiring(&html, "allow-all-applications").0,
        "setAllowAllApplications"
    );
    page.state(json!({"busy": {"desktop": false},
        "settings": {"allowPhysicalInput": false, "allowUnredactedImages": false}}));
    assert_eq!(
        page.checked("allow-physical-input"),
        Some(false),
        "a failed save restores the saved state"
    );
    assert_eq!(page.checked("allow-unredacted-images"), Some(false));
    page.state(json!({"trusted": false, "hasFolder": true, "busy": {"desktop": false}}));
    for id in [
        "allow-physical-input",
        "allow-unredacted-images",
        "allow-all-applications",
        "desktop-app-id",
        "desktop-app-path",
        "desktop-browse",
        "desktop-save",
        "desktop-clear",
    ] {
        assert!(page.disabled(id), "{id}");
    }
    page.state(json!({"busy": {"desktop": false}, "status": {"desktopError": HOSTILE}}));
    assert_eq!(page.text("desktop-error"), HOSTILE);
}

// ---- Browser setup ----

const EDGE: &str = "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe";

fn failed_browser() -> Value {
    json!({
        "failed": true, "preparing": false,
        "hosts": ["cdn.playwright.dev", "playwright.download.prss.microsoft.com", "<img src=x onerror=1>"],
        "expected": {"playwright": "1.64.1", "chromium": "156.0.8078.4", "revision": "1248"},
        "installed": [
            {"id": "msedge", "label": "Microsoft Edge", "path": EDGE, "version": "130.0.2849.80", "usable": true},
            {"id": "chromium", "label": "Chromium (snap)", "path": "/snap/bin/chromium", "usable": false,
             "note": "snap の説明 / Snap-packaged Chromium is not offered."},
        ],
        "using": null,
    })
}

/// Replaces: 'browser setup failure lists hosts, retries, offers installed
/// browsers by ID and renders as text'.
#[test]
fn browser_setup_lists_hosts_and_installed_browsers_as_text_and_offers_them_by_id() {
    let mut page = Page::new("en");
    page.state(
        json!({"browser": {"failed": false, "preparing": false, "hosts": [], "expected": {},
        "installed": [], "using": null}}),
    );
    assert_eq!(page.hidden("browser-setup"), Some(true));
    page.state(json!({"browser": failed_browser()}));
    assert_eq!(page.hidden("browser-setup"), Some(false));
    assert!(
        page.text("browser-setup-status")
            .contains("could not be prepared automatically")
    );
    assert_eq!(page.rows("browser-hosts").len(), 3);
    assert_eq!(page.cell("browser-hosts", 0, 0), "cdn.playwright.dev");
    assert_eq!(page.cell("browser-hosts", 0, 1), "Chromium and helpers");
    assert!(page.cell("browser-hosts", 1, 1).contains("mirror"));
    assert_eq!(page.cell("browser-hosts", 2, 0), "<img src=x onerror=1>");
    assert_eq!(page.cell("browser-hosts", 2, 1), "custom download host");
    assert_eq!(wiring(&html("en"), "browser-retry").0, "retryBrowserSetup");
    page.state(json!({"busy": {"browser": true}}));
    assert!(page.disabled("browser-retry"), "retry shows busy feedback");
    page.state(json!({"busy": {"browser": false}}));
    assert!(!page.disabled("browser-retry"));
    let rows = page.rows("browser-installed");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["cls"], "browser-item");
    assert_eq!(
        page.cell("browser-installed", 0, 0),
        "Microsoft Edge 130.0.2849.80"
    );
    assert_eq!(page.cell("browser-installed", 0, 1), EDGE);
    assert_eq!(
        page.cell("browser-installed", 0, 2),
        "Its major version differs from the tested 156."
    );
    let choose = &rows[0]["cells"][3];
    assert_eq!(choose["tag"], "button");
    assert_eq!(choose["text"], "Use this browser");
    assert_eq!(choose["action"], "useInstalledBrowser");
    assert_eq!(
        choose["send"],
        json!({"id": "msedge"}),
        "only the id is sent, never a path"
    );
    assert_eq!(choose["disabled"], false);
    assert_eq!(
        rows[1]["cells"].as_array().unwrap().len(),
        3,
        "a browser that is not usable gets a note instead of a button"
    );
    assert_eq!(
        page.cell("browser-installed", 1, 2),
        "Snap-packaged Chromium is not offered."
    );
    let compatibility = page.text("browser-compat");
    assert!(compatibility.contains("Playwright 1.64.1"));
    assert!(compatibility.contains("Chromium 156.0.8078.4 (revision 1248)"));
    assert!(compatibility.contains("not guaranteed"));
    assert_eq!(page.hidden("browser-installed-empty"), Some(true));
    let mut empty = failed_browser();
    empty["installed"] = json!([]);
    page.state(json!({"browser": empty}));
    assert_eq!(page.hidden("browser-installed-empty"), Some(false));
    let mut preparing = failed_browser();
    preparing["preparing"] = json!(true);
    page.state(json!({"browser": preparing}));
    assert!(page.disabled("browser-retry"));
    assert!(
        page.text("browser-setup-status")
            .contains("Preparing the browser")
    );
    let mut using = failed_browser();
    using["failed"] = json!(false);
    using["using"] = json!({"id": "msedge", "label": "Microsoft Edge", "path": "C:\\edge.exe", "version": "130.0.2849.80"});
    using["installed"].as_array_mut().unwrap().extend([
        json!({"id": "chrome", "label": "Chrome", "path": "<img src=x onerror=1>", "version": "156.9.1", "usable": true}),
        json!({"id": "preview", "label": "Developer Preview", "path": "/tmp/preview", "version": "unversioned", "usable": true}),
    ]);
    page.state(json!({"browser": using, "busy": {"browser": false}}));
    assert_eq!(page.hidden("browser-setup"), Some(false));
    assert_eq!(page.hidden("browser-use-auto"), Some(false));
    assert_eq!(
        page.text("browser-setup-status"),
        "Using the installed browser: Microsoft Edge 130.0.2849.80 C:\\edge.exe"
    );
    let rows = page.rows("browser-installed");
    assert_eq!(
        rows[0]["cells"][3]["disabled"], true,
        "the selected browser stays disabled"
    );
    for index in [2, 3] {
        let cells = rows[index]["cells"].as_array().unwrap();
        assert_eq!(cells.len(), 3, "the same or unknown major gets no warning");
        assert_eq!(cells[2]["disabled"], false);
    }
    assert_eq!(
        page.cell("browser-installed", 2, 1),
        "<img src=x onerror=1>"
    );
    assert_eq!(
        wiring(&html("en"), "browser-use-auto").0,
        "clearInstalledBrowser"
    );
    page.language("ja");
    assert!(page.text("browser-compat").contains("検証"));
    page.state(json!({"browser": failed_browser()}));
    assert_eq!(page.hidden("browser-use-auto"), Some(true));
}

/// Replaces: 'the proxy hostname toggle posts its own message, mirrors saved
/// state and stays workspace locked'.
#[test]
fn the_proxy_hostname_toggle_mirrors_the_saved_state_and_stays_workspace_locked() {
    let saved = |connect: bool| {
        json!({"browserProxyServer": "https://proxy.example:8443",
            "browserProxyConnectByHostname": connect, "sessionIdleMinutes": 15, "browserHeadless": true})
    };
    let mut page = Page::new("en");
    page.state(json!({"trusted": true, "hasFolder": true, "settings": saved(false)}));
    assert_eq!(page.checked("browser-proxy-connect-hostname"), Some(false));
    assert_eq!(
        page.text("session-idle-effective"),
        "Effective: 15 minutes; headless; proxy: https://proxy.example:8443"
    );
    assert_eq!(
        wiring(&html("en"), "browser-proxy-connect-hostname"),
        (
            "setBrowserProxyConnectByHostname".into(),
            "enabled".into(),
            String::new()
        )
    );
    page.state(json!({"busy": {"runtime": true}}));
    assert!(
        page.disabled("browser-proxy-connect-hostname"),
        "busy while saving"
    );
    page.state(json!({"busy": {"runtime": false}, "settings": saved(true)}));
    assert_eq!(page.checked("browser-proxy-connect-hostname"), Some(true));
    assert!(!page.disabled("browser-proxy-connect-hostname"));
    assert!(
        page.text("session-idle-effective")
            .ends_with(" (CONNECT by hostname)")
    );
    page.state(json!({"trusted": false, "hasFolder": true, "busy": {"runtime": false}}));
    assert!(page.disabled("browser-proxy-connect-hostname"));
}

// ---- AI summary, first-run checklist and collapsed groups ----

/// Replaces: 'broad URL and application defaults are shown and can be turned
/// off'.
#[test]
fn broad_url_and_application_defaults_are_shown_and_can_be_turned_off() {
    let page = shown(
        "en",
        Host {
            origins: vec![],
            mode: "all",
            flags: json!({"allowAllBrowserOrigins": true, "allowAllApplications": true}),
            settings: json!({"allowAllBrowserOrigins": true, "allowAllApplications": true}),
            ..Host::default()
        },
    );
    assert!(summary(&page).contains("all websites"));
    assert!(
        page.text("ai-summary-extra")
            .contains("all desktop applications")
    );
    assert_eq!(page.hidden("setup-checklist"), Some(true));
    assert_eq!(page.checked("allow-all-browser-origins"), Some(true));
    assert!(!page.disabled("allow-all-browser-origins"));
    assert_eq!(
        wiring(&html("en"), "allow-all-browser-origins"),
        (
            "setAllowAllBrowserOrigins".into(),
            "enabled".into(),
            String::new()
        )
    );
}

const ASK_SENTENCE: &str = "ブラウザーでは example.com を閲覧し、通常のクリックや入力ができます。送信などの重要な操作と、ページが保存のために送る通信は、VS Code の確認画面で内容を承認した場合のみ実行されます。デスクトップでは通常操作を実行でき、削除や送信などの重要なネイティブ操作の前に確認します。通常操作に伴う保存や自動保存は発生することがあります（都度承認）。";

/// Replaces: 'the summary states what the AI can do for read only, standard,
/// ask and allow-all, and nothing more'.
#[test]
fn the_summary_states_what_the_ai_can_do_for_each_tier_and_nothing_more() {
    let of = |language: &str, mode: &'static str, effective: Option<&'static str>| {
        summary(&shown(
            language,
            Host {
                mode,
                effective_mode: effective,
                ..Host::default()
            },
        ))
    };
    assert_eq!(
        of("ja", "read_only", None),
        "AI は example.com を閲覧できます。クリックや入力はできません（読み取り専用）。"
    );
    assert_eq!(
        of("ja", "standard", None),
        "ブラウザーでは example.com を閲覧し、通常のクリックや入力ができます。送信などの重要な操作と、ページが保存のために送る通信はブロックされるため、変更を保存できない場合があります。デスクトップでは通常操作を実行でき、保存や自動保存が発生することがあります（標準）。"
    );
    assert_eq!(of("ja", "ask", None), ASK_SENTENCE);
    let all = of("ja", "read_only", Some("all"));
    assert!(
        all.starts_with("AI は example.com で、確認なしにあらゆる操作")
            && all.ends_with("（全操作）。")
    );
    assert_eq!(
        of("en", "read_only", None),
        "The AI can view example.com. It cannot click or type (read only)."
    );
    let standard = of("en", "standard", None);
    assert!(
        standard
            .starts_with("In the browser, the AI can view example.com and use ordinary controls.")
    );
    assert!(standard.ends_with(
        "On desktop, ordinary actions remain available and may save or autosave data (standard)."
    ));
    let ask = of("en", "ask", None);
    assert!(ask.contains(
        "On desktop, ordinary actions remain available; approval is requested before consequential native actions"
    ));
    assert!(ask.ends_with("(ask each time)."));
    let html = html("ja");
    assert!(html.contains("New trusted workspaces start with all operations"));
    assert!(html.contains(
        "A confirmation dialog appears when you manually switch from a limited mode to All operations"
    ));
}

/// Replaces: 'the summary covers emergency stop, disabled MCP, missing
/// origins and an untrusted workspace without claiming access'.
#[test]
fn the_summary_claims_no_access_when_stopped_disabled_without_origins_or_untrusted() {
    let standard = Host {
        mode: "standard",
        ..Host::default()
    };
    let mut page = shown("ja", standard.clone());
    assert!(summary(&page).contains("閲覧し"));
    show(
        &mut page,
        Host {
            stopped: true,
            ..standard.clone()
        },
    );
    assert_eq!(
        summary(&page),
        "緊急停止中です。操作を再開するまで、AI は何も実行できません。"
    );
    assert_eq!(page.hidden("ai-summary-extra"), Some(true));
    show(&mut page, standard);
    assert!(
        summary(&page).contains("閲覧し"),
        "resuming restores the grant description"
    );
    let ask = Host {
        mode: "ask",
        ..Host::default()
    };
    show(
        &mut page,
        Host {
            enabled: false,
            ..ask.clone()
        },
    );
    assert_eq!(
        summary(&page),
        "このワークスペースでは MCP が無効です。AI は何もできません。"
    );
    show(
        &mut page,
        Host {
            origins: vec![],
            ..ask.clone()
        },
    );
    assert_eq!(
        summary(&page),
        "MCP は有効ですが、許可された Web サイトがないため、AI はブラウザーを操作できません。"
    );
    show(
        &mut page,
        Host {
            trusted: false,
            ..ask
        },
    );
    assert!(summary(&page).starts_with("信頼済みのフォルダーを開くまで MCP は使えません。"));
    assert!(!summary(&page).contains("閲覧") && !summary(&page).contains("クリック"));
    let mut english = shown(
        "en",
        Host {
            stopped: true,
            ..Host::default()
        },
    );
    assert_eq!(
        summary(&english),
        "Emergency stop is active. The AI cannot do anything until you resume operations."
    );
    show(
        &mut english,
        Host {
            enabled: false,
            ..Host::default()
        },
    );
    assert_eq!(
        summary(&english),
        "MCP is off in this workspace, so the AI can do nothing."
    );
    show(
        &mut english,
        Host {
            origins: vec![],
            ..Host::default()
        },
    );
    assert_eq!(
        summary(&english),
        "MCP is on, but no websites are allowed, so the AI cannot use the browser."
    );
}

/// Replaces: 'the summary follows the effective permissions, not the
/// requested settings'.
#[test]
fn the_summary_follows_the_effective_permissions_not_the_requested_settings() {
    let standard = Host {
        mode: "standard",
        ..Host::default()
    };
    let mut page = shown(
        "ja",
        Host {
            effective_origins: Some(vec![]),
            effective_mode: Some("read_only"),
            reasons: vec!["grants denied"],
            ..standard.clone()
        },
    );
    assert!(!summary(&page).contains("閲覧") && !summary(&page).contains("クリック"));
    assert!(summary(&page).contains("許可された Web サイトがない"));
    show(
        &mut page,
        Host {
            effective_mode: Some("read_only"),
            ..standard.clone()
        },
    );
    assert!(
        summary(&page).contains("クリックや入力はできません（読み取り専用）"),
        "a lower effective tier wins"
    );
    show(
        &mut page,
        Host {
            mcp_error: Some("権限設定が無効です。"),
            ..standard
        },
    );
    assert!(summary(&page).starts_with("MCP の設定に問題があります。"));
    assert!(
        !summary(&page).contains("閲覧") && !summary(&page).contains("クリック"),
        "a configuration error claims no capability"
    );
    assert_eq!(page.hidden("ai-summary-extra"), Some(true));
}

/// Replaces: 'the summary lists origins as text, abbreviates long lists and
/// names other grants that are on'.
#[test]
fn the_summary_lists_origins_as_text_abbreviates_and_names_other_grants() {
    let mut page = shown(
        "ja",
        Host {
            origins: vec![
                "https://example.com",
                "http://localhost:3000",
                "https://a.example",
                "https://b.example",
            ],
            ..Host::default()
        },
    );
    assert!(
        summary(&page)
            .starts_with("AI は example.com、http://localhost:3000 ほか 2 件 を閲覧できます。")
    );
    assert_eq!(
        page.hidden("ai-summary-extra"),
        Some(true),
        "nothing extra is on"
    );
    show(
        &mut page,
        Host {
            origins: vec!["<img src=x onerror=alert(1)> / x"],
            ..Host::default()
        },
    );
    // The separator would split the bilingual text, so it is flattened inside origin names.
    assert!(
        summary(&page).contains("<img src=x onerror=alert(1)>/x"),
        "hostile text stays literal text"
    );
    show(
        &mut page,
        Host {
            desktop_app_id: "com.example.app",
            flags: json!({"allowPhysicalInput": true, "allowLoopback": true, "allowPrivateNetwork": true,
                "allowPersonalData": true, "allowUnredactedImages": true}),
            ..Host::default()
        },
    );
    assert_eq!(page.hidden("ai-summary-extra"), Some(false));
    assert_eq!(
        page.text("ai-summary-extra"),
        "ほかに有効な設定: デスクトップアプリ com.example.app、物理入力、無加工のネイティブ画像、ループバック、プライベートネットワーク、個人データの表示。"
    );
    show(
        &mut page,
        Host {
            flags: json!({"allowPhysicalInput": false}),
            ..Host::default()
        },
    );
    assert_eq!(page.hidden("ai-summary-extra"), Some(true));
    assert_eq!(page.text("ai-summary-extra"), "");
}

/// Replaces: 'the summary is re-rendered when the display language changes
/// and posts nothing to the host'. Contract change (design 4.1): see the
/// language switch test; no setting is written (`panel::tests`).
#[test]
fn the_summary_is_rendered_again_when_the_display_language_changes() {
    let mut page = shown(
        "ja",
        Host {
            mode: "ask",
            desktop_app_id: "app.id",
            ..Host::default()
        },
    );
    assert_eq!(summary(&page), ASK_SENTENCE);
    page.language("en");
    assert!(
        summary(&page)
            .starts_with("In the browser, the AI can view example.com and use ordinary controls.")
    );
    assert_eq!(
        page.text("ai-summary-extra"),
        "Also on: desktop app app.id."
    );
}

// ---- Standing site-write grants: listed and revocable, never created here ----

const GRANT_ID: &str = "0123abcd-0123-4abc-8def-0123456789ab";
const OTHER_GRANT: &str = "fedcba98-0123-4abc-8def-0123456789ab";

fn grant(id: &str, origin: &str, uses: u64) -> Value {
    json!({"id": id, "origin": origin, "scope": "site_writes",
        "created_at": NOW - 5 * 60_000, "expires_at": NOW + 25 * 60_000, "uses": uses})
}

fn with_grants(mode: &'static str, grants: Value) -> Page {
    let mut page = Page::new("ja");
    page.state = Host {
        mode,
        ..Host::default()
    }
    .state();
    page.state["grants"] = grants;
    page.render();
    page
}

/// Replaces: 'the summary mentions a standing site grant in ask mode, lists
/// it with its remaining time and a revoke button that only posts
/// revokeSiteGrant'.
#[test]
fn a_standing_grant_is_named_in_the_summary_and_listed_with_time_and_a_revoke_button() {
    let mut page = with_grants("ask", json!([]));
    assert_eq!(
        summary(&page),
        ASK_SENTENCE,
        "without a grant the pinned sentence is unchanged"
    );
    assert_eq!(page.hidden("site-grants"), Some(true));
    page.state(json!({"grants": [grant(GRANT_ID, "https://example.com", 3)]}));
    assert_eq!(
        summary(&page),
        format!(
            "{ASK_SENTENCE} いま 1 件のサイトで、書き込み通信を確認なしに送る継続許可が有効です（最長 30 分。認証情報を含む通信と購入・支払いに関わる操作は毎回確認）。"
        )
    );
    assert_eq!(page.hidden("site-grants"), Some(false));
    let rows = page.rows("site-grants");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["key"], GRANT_ID);
    assert_eq!(page.cell("site-grants", 0, 0), "https://example.com");
    assert_eq!(page.cell("site-grants", 0, 1), "残り 25 分・3 回使用");
    let revoke = &rows[0]["cells"][2];
    assert_eq!(revoke["tag"], "button");
    assert_eq!(revoke["text"], "取り消す");
    assert_eq!(
        revoke["attrs"]["aria-label"],
        "書き込みの継続許可を取り消す"
    );
    assert_eq!(revoke["action"], "revokeSiteGrant");
    assert_eq!(
        revoke["send"],
        json!({"id": GRANT_ID}),
        "revoking sends exactly the id"
    );
    assert_eq!(revoke["disabled"], false);
    page.state(json!({"busy": {"grants": true}}));
    assert_eq!(
        page.rows("site-grants")[0]["cells"][2]["disabled"],
        true,
        "a busy host keeps the buttons off"
    );
    page.state(json!({"busy": {"grants": false}}));
    assert_eq!(page.rows("site-grants")[0]["cells"][2]["disabled"], false);
    // The remaining minutes are rounded up and follow the clock.
    page.now = NOW + 90_000;
    page.render();
    assert_eq!(page.cell("site-grants", 0, 1), "残り 24 分・3 回使用");
    // The host drops the grant: the list hides and the pinned sentence returns.
    page.state(json!({"grants": []}));
    assert_eq!(page.hidden("site-grants"), Some(true));
    assert!(page.rows("site-grants").is_empty());
    assert_eq!(summary(&page), ASK_SENTENCE);
    // Nothing in the markup or in a render can create or widen a grant.
    let actions: BTreeSet<String> = regex::Regex::new("data-adl-action=\"([^\"]+)\"")
        .unwrap()
        .captures_iter(&html("ja"))
        .map(|found| found[1].to_owned())
        .collect();
    assert!(
        actions
            .iter()
            .all(|action| !action.to_lowercase().contains("grant")),
        "{actions:?}"
    );
}

/// Replaces: 'standing grants are named only in ask mode, counted per site,
/// filtered when malformed, and shown in both languages'.
#[test]
fn standing_grants_are_named_only_in_ask_mode_counted_filtered_and_bilingual() {
    let second = grant(OTHER_GRANT, "https://other.example", 0);
    let first = grant(GRANT_ID, "https://example.com", 3);
    let mut page = with_grants(
        "ask",
        json!([
            null,
            {"id": GRANT_ID},
            {"id": "x", "origin": "https://a.example", "expires_at": "soon", "uses": 1},
            {"id": "y", "origin": "", "expires_at": NOW + 60_000, "uses": 1},
            first,
            second,
        ]),
    );
    assert_eq!(
        page.rows("site-grants").len(),
        2,
        "rows without a usable id, origin, expiry or count are dropped"
    );
    assert!(
        summary(&page)
            .contains("いま 2 件のサイトで、書き込み通信を確認なしに送る継続許可が有効です")
    );
    assert_eq!(page.cell("site-grants", 1, 1), "残り 25 分・0 回使用");
    for mode in ["read_only", "standard"] {
        let other = with_grants(mode, json!([first]));
        assert!(
            !summary(&other).contains("継続許可"),
            "{mode} never mentions a grant"
        );
        assert_eq!(
            other.rows("site-grants").len(),
            1,
            "but the grant stays listed and revocable"
        );
    }
    let mut stopped = Page::new("ja");
    stopped.state = Host {
        mode: "ask",
        stopped: true,
        ..Host::default()
    }
    .state();
    stopped.state["grants"] = json!([first]);
    stopped.render();
    assert!(summary(&stopped).starts_with("緊急停止中です"));
    assert!(!summary(&stopped).contains("継続許可"));
    page.state(json!({"grants": [first]}));
    page.language("en");
    assert!(summary(&page).ends_with(
        "(ask each time). Standing write permission is active for 1 site (up to 30 minutes; credential and payment-like requests still ask)."
    ));
    assert_eq!(page.cell("site-grants", 0, 1), "25 min left, used 3 times");
    let revoke = &page.rows("site-grants")[0]["cells"][2];
    assert_eq!(revoke["text"], "Revoke");
    assert_eq!(
        revoke["attrs"]["aria-label"],
        "Revoke standing write grant https://example.com"
    );
    page.state(json!({"grants": [first, second]}));
    assert!(summary(&page).contains("active for 2 sites"));
}

/// Replaces: 'hostile origin text in a grant stays text, and a grant that ran
/// out locally disappears at the next refresh'. The refresh is the sidecar's
/// 30 second timer now (design 4.1); here it is a render at a later time.
#[test]
fn a_hostile_grant_origin_stays_text_and_a_grant_that_ran_out_disappears_at_the_next_refresh() {
    let hostile = "<img src=x onerror=alert(1)> / x";
    let mut page = with_grants("ask", json!([grant(GRANT_ID, hostile, 3)]));
    assert_eq!(page.cell("site-grants", 0, 0), hostile);
    let revoke = &page.rows("site-grants")[0]["cells"][2];
    assert!(
        revoke["attrs"]["aria-label"]
            .as_str()
            .unwrap()
            .starts_with("書き込みの継続許可を取り消す")
    );
    let mut expiring = grant(GRANT_ID, "https://example.com", 1);
    expiring["expires_at"] = json!(NOW + 40);
    page.state(json!({"grants": [expiring]}));
    assert_eq!(page.hidden("site-grants"), Some(false));
    assert!(summary(&page).contains("継続許可"));
    assert_eq!(page.cell("site-grants", 0, 1), "残り 1 分・1 回使用");
    page.now = NOW + 80;
    page.render();
    assert_eq!(page.hidden("site-grants"), Some(true));
    assert!(page.rows("site-grants").is_empty());
    assert_eq!(summary(&page), ASK_SENTENCE);
}

/// Replaces: 'republishing the grant list after a use keeps keyboard focus on
/// the same revoke button'. The script keeps a row whose key stays (checked
/// in Chromium by `tests/panel_webview.rs`); here: the key is the grant id,
/// the row keeps its shape, and no render moves focus by itself.
#[test]
fn republishing_the_grant_list_keeps_each_grants_row_and_moves_no_focus() {
    let rows = |uses: u64| {
        json!([
            grant(GRANT_ID, "https://example.com", uses),
            grant(OTHER_GRANT, "https://other.example", 0)
        ])
    };
    let mut page = with_grants("ask", rows(3));
    let shape = |page: &Page| -> Vec<(Value, Vec<Value>)> {
        page.rows("site-grants")
            .iter()
            .map(|row| {
                (
                    row["key"].clone(),
                    row["cells"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|cell| cell["tag"].clone())
                        .collect(),
                )
            })
            .collect()
    };
    let before = shape(&page);
    page.state(json!({"grants": rows(4)}));
    assert_eq!(
        shape(&page),
        before,
        "the rows of both grants are updated in place"
    );
    assert_eq!(page.cell("site-grants", 0, 1), "残り 25 分・4 回使用");
    page.state(json!({"grants": [grant(GRANT_ID, "https://example.com", 4)]}));
    assert_eq!(
        shape(&page),
        before[..1],
        "a grant that ended leaves no row behind"
    );
    assert!(
        page.focused.is_empty(),
        "nothing is focused when the user did not ask for it"
    );
}

fn setup(enabled: bool, origins: Vec<&'static str>, mode: &'static str) -> Host {
    Host {
        enabled,
        origins,
        mode,
        ..Host::default()
    }
}

/// Replaces: 'the checklist is shown on a fresh install, states done and
/// to-do in words, and hides itself when setup is complete'.
#[test]
fn the_checklist_shows_on_a_fresh_install_states_progress_in_words_and_hides_when_complete() {
    let mut page = Page::new("ja");
    page.render();
    assert_eq!(
        page.hidden("setup-checklist"),
        Some(true),
        "nothing is known yet: the checklist stays hidden"
    );
    show(&mut page, setup(false, vec![], "read_only"));
    assert_eq!(page.hidden("setup-checklist"), Some(false));
    assert_eq!(page.hidden("setup-reopen"), Some(true));
    for name in SETUP_STEPS {
        assert_eq!(
            page.text(&format!("setup-state-{name}")),
            "未完了",
            "{name} states its status in words"
        );
        assert_eq!(page.text(&format!("setup-mark-{name}")), "○");
        assert_eq!(
            page.hidden(&format!("setup-go-{name}")),
            Some(false),
            "{name} offers a way to the control"
        );
        assert_eq!(
            page.element(&format!("setup-step-{name}")).attrs["data-done"],
            "false"
        );
    }
    assert_eq!(page.text("setup-progress"), "0/3 完了");
    show(&mut page, setup(true, vec![], "read_only"));
    assert_eq!(page.text("setup-state-mcp"), "完了");
    assert_eq!(page.text("setup-mark-mcp"), "✓");
    assert_eq!(page.element("setup-step-mcp").attrs["data-done"], "true");
    assert_eq!(
        page.hidden("setup-go-mcp"),
        Some(true),
        "a finished step has no button"
    );
    assert_eq!(page.hidden("setup-go-origin"), Some(false));
    assert_eq!(page.text("setup-progress"), "1/3 完了");
    show(
        &mut page,
        setup(true, vec!["https://example.com"], "read_only"),
    );
    assert_eq!(
        page.hidden("setup-checklist"),
        Some(false),
        "read only keeps the third step open"
    );
    assert_eq!(page.text("setup-state-tier"), "未完了");
    assert_eq!(page.text("setup-progress"), "2/3 完了");
    show(
        &mut page,
        Host {
            settings: json!({"operationModeConfirmed": true}),
            ..setup(true, vec!["https://example.com"], "read_only")
        },
    );
    assert_eq!(page.text("setup-progress"), "3/3 完了");
    assert_eq!(
        page.hidden("setup-checklist"),
        Some(true),
        "an explicitly configured read-only tier completes setup"
    );
    show(
        &mut page,
        setup(true, vec!["https://example.com"], "standard"),
    );
    assert_eq!(
        page.hidden("setup-checklist"),
        Some(true),
        "complete setup hides the checklist"
    );
    assert_eq!(page.hidden("setup-reopen"), Some(true));
    for name in SETUP_STEPS {
        assert_eq!(page.text(&format!("setup-state-{name}")), "完了");
    }
    show(&mut page, setup(true, vec!["https://example.com"], "ask"));
    assert_eq!(page.hidden("setup-checklist"), Some(true));
    show(
        &mut page,
        Host {
            effective_mode: Some("all"),
            ..setup(true, vec!["https://example.com"], "read_only")
        },
    );
    assert_eq!(
        page.hidden("setup-checklist"),
        Some(true),
        "the allow-all tier counts as chosen"
    );
    let english = shown("en", setup(false, vec![], "read_only"));
    assert_eq!(english.text("setup-state-mcp"), "To do");
    assert_eq!(english.text("setup-progress"), "0 of 3 done");
}

/// Replaces: 'the checklist can be dismissed, stays dismissed through the
/// webview state API, and can be shown again'. The dismissal is a
/// presentation message now; it is still kept in the webview state and writes
/// no setting (`panel::tests`).
#[test]
fn the_checklist_can_be_dismissed_stays_dismissed_and_can_be_shown_again() {
    let unfinished = setup(true, vec!["https://example.com"], "read_only");
    let mut page = Page::with_saved("ja", json!({"other": "kept"}));
    show(&mut page, unfinished.clone());
    assert_eq!(page.hidden("setup-checklist"), Some(false));
    assert!(
        page.last.get("persist").is_none(),
        "nothing is stored before the user acts"
    );
    page.presenter.setup_dismiss();
    page.render();
    assert_eq!(page.hidden("setup-checklist"), Some(true));
    assert_eq!(
        page.hidden("setup-reopen"),
        Some(false),
        "a dismissed unfinished setup stays reachable"
    );
    assert_eq!(
        page.persisted,
        json!({"other": "kept", "setupDismissed": true})
    );
    assert_eq!(
        page.focused,
        ["setup-reopen"],
        "focus moves to the reopen control instead of being lost"
    );
    show(&mut page, unfinished.clone());
    assert_eq!(
        page.hidden("setup-checklist"),
        Some(true),
        "later states keep it dismissed"
    );
    assert_eq!(
        page.focused,
        ["setup-reopen"],
        "and focus is moved only once"
    );
    // A new webview (the sidebar reopened) restores the dismissal.
    let mut again = Page::with_saved("ja", page.persisted.clone());
    show(&mut again, unfinished);
    assert_eq!(again.hidden("setup-checklist"), Some(true));
    assert_eq!(again.hidden("setup-reopen"), Some(false));
    assert!(again.focused.is_empty());
    again.presenter.setup_reopen();
    again.render();
    assert_eq!(again.hidden("setup-checklist"), Some(false));
    assert_eq!(again.hidden("setup-reopen"), Some(true));
    assert_eq!(again.persisted["setupDismissed"], false);
    assert_eq!(
        again.focused,
        ["setup-go-tier"],
        "showing it again focuses the first open step"
    );
    // Completing setup while dismissed leaves neither the checklist nor the link.
    again.presenter.setup_dismiss();
    show(
        &mut again,
        setup(true, vec!["https://example.com"], "standard"),
    );
    assert_eq!(again.hidden("setup-checklist"), Some(true));
    assert_eq!(again.hidden("setup-reopen"), Some(true));
    assert_eq!(
        again.focused,
        ["setup-go-tier"],
        "a hidden link is not focused"
    );
    let html = html("ja");
    assert_eq!(wiring(&html, "setup-dismiss").0, "ui.setupDismiss");
    assert_eq!(wiring(&html, "setup-reopen").0, "ui.setupReopen");
}

/// Replaces: 'checklist buttons open any collapsed group, scroll to and focus
/// the right control, and change no setting'. Opening the enclosing group
/// and scrolling are what the script does for a `focus` instruction (checked
/// in Chromium by `tests/panel_webview.rs`).
#[test]
fn checklist_buttons_focus_the_right_control_once_and_change_no_setting() {
    let mut page = shown("ja", setup(false, vec![], "read_only"));
    for (step, target) in [
        ("mcp", "enabled"),
        ("origin", "origin-input"),
        ("tier", "operation-mode"),
    ] {
        assert!(
            tag(&html("ja"), &format!("setup-go-{step}")).contains(&format!(
                "data-adl-action=\"ui.setupGo\" data-adl-send='{{\"step\":\"{step}\"}}'"
            ))
        );
        page.presenter.setup_go(step);
        page.render();
        assert_eq!(page.focused.last().map(String::as_str), Some(target));
        page.render();
    }
    assert_eq!(
        page.focused,
        ["enabled", "origin-input", "operation-mode"],
        "each request focuses once, however often the render is repeated"
    );
    page.presenter.setup_go("unknown");
    page.render();
    assert_eq!(page.focused.len(), 3);
    assert_eq!(
        page.checked("enabled"),
        Some(false),
        "the checklist never flips the setting itself"
    );
}

/// Replaces: 'collapsed groups open by themselves for problems and elevated
/// grants, once, so the user can close them'.
#[test]
fn collapsed_groups_open_by_themselves_for_problems_and_elevated_grants_once() {
    let mut page = shown("ja", Host::default());
    let groups = [
        "grants-details",
        "permissions-details",
        "advanced-details",
        "desktop-details",
        "clients-details",
    ];
    for id in groups {
        assert!(!page.open(id), "{id} starts collapsed");
        assert!(
            !tag(&html("ja"), id).contains(" open"),
            "groups start collapsed in the markup; a render opens them"
        );
    }
    let loopback = Host {
        flags: json!({"allowLoopback": true}),
        ..Host::default()
    };
    show(&mut page, loopback.clone());
    assert!(
        page.open("grants-details"),
        "an elevated grant reveals its toggle"
    );
    page.close("grants-details");
    show(&mut page, loopback);
    assert!(
        !page.open("grants-details"),
        "a repeated state does not fight the user"
    );
    show(
        &mut page,
        Host {
            reasons: vec!["Native runtime is not ready"],
            ..Host::default()
        },
    );
    assert!(
        page.open("permissions-details"),
        "effective-permission warnings stay visible"
    );
    show(
        &mut page,
        Host {
            status: json!({"runtimeError": "設定値が無効です。"}),
            ..Host::default()
        },
    );
    assert!(
        page.open("advanced-details"),
        "runtime errors are not hidden in the collapsed group"
    );
    show(
        &mut page,
        Host {
            settings: json!({"allowPhysicalInput": true}),
            ..Host::default()
        },
    );
    assert!(
        page.open("desktop-details"),
        "physical input shows its warning"
    );
    page.state(json!({"clients": {"busy": false, "error": "",
        "rows": [{"name": "Codex", "detected": true, "status": "conflict", "message": "exists"}]}}));
    assert!(page.open("clients-details"), "a client conflict is visible");
    assert_eq!(
        page.text("clients-state"),
        "0 件に登録済み",
        "the collapsed heading carries the count"
    );
    // A problem that went away and comes back opens the group again.
    page.close("grants-details");
    show(
        &mut page,
        Host {
            flags: json!({"allowLoopback": true}),
            ..Host::default()
        },
    );
    assert!(page.open("grants-details"));
    show(
        &mut page,
        Host {
            settings: json!({"desktopAppId": "com.example.app"}),
            ..Host::default()
        },
    );
    assert_eq!(page.text("desktop-state"), "com.example.app");
    show(
        &mut page,
        Host {
            settings: json!({"desktopAppId": ""}),
            ..Host::default()
        },
    );
    assert_eq!(page.text("desktop-state"), "未設定");
    // The loopback suggestion points at the toggle inside More grants, so it reveals the group.
    let mut typed = shown(
        "ja",
        Host {
            settings: json!({"allowLoopback": false}),
            ..Host::default()
        },
    );
    assert!(!typed.open("grants-details"));
    typed.origin_input("http://localhost:3000");
    assert!(typed.open("grants-details"));
    // A new webview starts collapsed, so what is wrong now opens again.
    let mut reopened = shown(
        "ja",
        Host {
            flags: json!({"allowLoopback": true}),
            ..Host::default()
        },
    );
    assert!(reopened.open("grants-details"));
    reopened.presenter.ready(&json!(null));
    reopened.elements.clear();
    reopened.render();
    assert!(reopened.open("grants-details"));
}

// ---- The markup ----

/// Replaces: 'every control the panel had before is still present with the
/// same ID'.
#[test]
fn every_control_the_panel_had_before_is_still_present_with_the_same_id() {
    let html = html("ja");
    let ids: Vec<&str> = "allow-loopback allow-personal-data allow-physical-input allow-private-network allow-unredacted-images auto-update
    browser-compat browser-headless browser-hosts browser-installed browser-installed-empty browser-proxy-connect-hostname browser-proxy-server
    browser-retry browser-setup browser-setup-status browser-use-auto check-now check-updates clients-disable clients-enable clients-error
    clients-list clients-refresh clients-status clients-title desktop-app-id desktop-app-path desktop-browse desktop-clear desktop-error
    desktop-notice desktop-os-hint desktop-save desktop-title emergency-stop enabled enabled-error enabled-hint global-error loopback-suggestion
    mcp-error mcp-status open-logs open-settings operation-mode operation-mode-error origin-add origin-input origins-error origins-list
    permissions permissions-hint private-network-suggestion resource-origin-add resource-origin-input resource-origins-list resume-operations
    runtime-settings-error session-idle-effective session-idle-minutes stopped-status ui-language update-source update-status updates-title
    version workspace-title"
        .split_whitespace()
        .collect();
    assert_eq!(ids.len(), 68);
    for id in &ids {
        assert_eq!(
            html.matches(&format!("id=\"{id}\"")).count(),
            1,
            "{id} appears exactly once"
        );
    }
    for name in SETUP_STEPS {
        for kind in ["step", "mark", "state", "go"] {
            assert!(html.contains(&format!("id=\"setup-{kind}-{name}\"")));
        }
    }
    // Every element a render names exists (a typo would silently lose an
    // instruction), for a state that exercises every part of the panel.
    let mut page = shown(
        "ja",
        Host {
            mode: "ask",
            ..Host::default()
        },
    );
    page.presenter.picked("/x", Some("x"), true, &[]);
    page.presenter.setup_dismiss();
    page.state(json!({
        "platform": "linux",
        "browser": failed_browser(),
        "clients": two_clients(),
        "grants": [grant(GRANT_ID, "https://example.com", 1)],
    }));
    let named = touched(&page.last);
    for id in &named {
        assert_eq!(
            html.matches(&format!("id=\"{id}\"")).count(),
            1,
            "instruction target {id}"
        );
    }
    // Every element the script reads a field from or clicks for Enter exists.
    let linked = regex::Regex::new("data-adl-(?:with|enter)=\"([^\"]+)\"").unwrap();
    for found in linked.captures_iter(&html) {
        for id in found[1].split(' ') {
            assert!(html.contains(&format!("id=\"{id}\"")), "{id}");
            assert!(
                found[0].starts_with("data-adl-enter")
                    || tag(&html, id).contains("data-adl-field="),
                "{id} names its field"
            );
        }
    }
    // The controls that never sent anything still send nothing.
    for id in ["version", "update-source", "permissions", "ai-summary"] {
        assert!(!tag(&html, id).contains("data-adl-"), "{id}");
    }
    assert_eq!(wiring(&html, "open-logs").0, "openLogs");
    assert_eq!(wiring(&html, "open-settings").0, "openWorkspaceSettings");
}

fn details_blocks(html: &str) -> Vec<&str> {
    let mut blocks = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find("<details") {
        let end = start + rest[start..].find("</details>").unwrap() + "</details>".len();
        blocks.push(&rest[start..end]);
        rest = &rest[end..];
    }
    blocks
}

/// Replaces: 'the emergency stop, the permission tier and the summary are
/// never inside a collapsed group'.
#[test]
fn the_emergency_stop_the_tier_and_the_summary_are_never_inside_a_collapsed_group() {
    let html = html("ja");
    let groups = details_blocks(&html);
    assert!(
        groups.len() >= 5,
        "the rarely changed controls sit in groups"
    );
    for group in &groups {
        for id in [
            "emergency-stop",
            "resume-operations",
            "stopped-status",
            "operation-mode",
            "operation-mode-error",
            "permissions-hint",
            "enabled",
            "origin-input",
            "origins-error",
            "ai-summary",
            "site-grants",
            "setup-checklist",
            "mcp-error",
            "enabled-error",
        ] {
            assert!(
                !group.contains(&format!("id=\"{id}\"")),
                "{id} stays outside <details>"
            );
        }
        assert!(!group[..group.find('>').unwrap()].contains(" open"));
    }
    // The Allow-all warning is not attached to a collapsed control.
    let mut visible = html.clone();
    for group in &groups {
        visible = visible.replace(group, "");
    }
    assert!(visible.contains("All operations lets the AI submit forms, delete, buy or pay"));
    // Error lines inside groups are revealed by a render when they have text.
    for id in ["clients-error", "desktop-error", "runtime-settings-error"] {
        assert!(
            groups
                .iter()
                .any(|group| group.contains(&format!("id=\"{id}\""))),
            "{id}"
        );
    }
}

/// Replaces: 'the summary is a polite status region and the checklist is real
/// text with keyboard-focusable buttons'.
#[test]
fn the_summary_is_a_polite_status_region_and_the_checklist_has_focusable_buttons() {
    let html = html("ja");
    assert!(html.contains(
        "<div id=\"ai-summary-box\" role=\"status\" aria-live=\"polite\" aria-atomic=\"true\" aria-labelledby=\"ai-summary-label\">"
    ));
    assert!(html.contains("<p class=\"summary-label\" id=\"ai-summary-label\">"));
    assert!(html.contains(
        "<div class=\"checklist\" id=\"setup-checklist\" role=\"group\" aria-labelledby=\"setup-checklist-title\" hidden>"
    ));
    assert!(html.contains("<h4 class=\"checklist-title\" id=\"setup-checklist-title\">"));
    assert!(
        html.contains("<ol class=\"checklist-items\">"),
        "the steps are a real ordered list"
    );
    let checklist =
        &html[html.find("id=\"setup-checklist\"").unwrap()..html.find("id=\"enabled\"").unwrap()];
    let buttons: Vec<&str> = regex::Regex::new("<button\\b[^>]*>")
        .unwrap()
        .find_iter(checklist)
        .map(|found| found.as_str())
        .collect();
    assert_eq!(buttons.len(), 4, "dismiss plus one button per step");
    let bilingual = regex::Regex::new("aria-label=\"[^\"]* / [^\"]*\"").unwrap();
    for button in buttons {
        assert!(button.contains("type=\"button\""));
        assert!(
            bilingual.is_match(button),
            "each button has a bilingual accessible name"
        );
        assert!(
            !button.contains("tabindex=\"-1\""),
            "buttons stay keyboard focusable"
        );
    }
    for name in SETUP_STEPS {
        assert!(checklist.contains(&format!("id=\"setup-state-{name}\"")));
        assert!(checklist.contains(&format!("id=\"setup-mark-{name}\"")));
    }
    assert!(tag(&html, "setup-reopen").contains("class=\"link-button\""));
    assert!(tag(&html, "setup-reopen").ends_with(" hidden>"));
    // The bilingual names are rendered in one language at a time.
    let page = shown("ja", Host::default());
    assert_eq!(
        page.element("setup-go-mcp").attrs["aria-label"],
        "MCP の有効化の設定へ移動"
    );
    assert_eq!(
        page.element("site-grants").attrs["aria-label"],
        "書き込みの継続許可"
    );
}

/// Replaces: 'every new Japanese string has an English twin in the data-i18n
/// pattern'.
#[test]
fn every_japanese_string_has_an_english_twin() {
    let japanese = regex::Regex::new("[\u{3040}-\u{30ff}\u{4e00}-\u{9fff}]").unwrap();
    let source =
        regex::Regex::new("(?s)<p class=\"hint\"><span data-i18n-ja>更新元.*?</p>").unwrap();
    let option = regex::Regex::new("(?s)<option\\b.*?</option>").unwrap();
    let span = regex::Regex::new("<span data-i18n-ja>[^<]*</span>").unwrap();
    let tags = regex::Regex::new("<[^>]*>").unwrap();
    for language in ["ja", "en"] {
        let html = source.replace(&html(language), "").into_owned();
        let text = option.replace_all(&html, "");
        let text = span.replace_all(&text, "");
        let text = tags.replace_all(&text, ">");
        assert!(
            !japanese.is_match(&text),
            "Japanese text only appears inside data-i18n-ja spans"
        );
        assert_eq!(
            html.matches("data-i18n-ja").count(),
            html.matches("data-i18n-en").count()
        );
    }
    let html = html("ja");
    assert!(html.contains(
        "<span data-i18n-ja>いまの AI の権限</span><span data-i18n-en>What the AI can do now</span>"
    ));
    assert!(html.contains(
        "<ul class=\"client-list\" id=\"site-grants\" aria-label=\"書き込みの継続許可 / Standing write grants\" hidden></ul>"
    ));
    assert!(html.contains(
        "<span data-i18n-ja>はじめの設定</span><span data-i18n-en>First-time setup</span>"
    ));
    // Every bilingual attribute and option label of the markup is sent in
    // the language on display, so none stays as "ja / en" on screen.
    let localized = markup_of("ja")["localized"].as_array().unwrap().clone();
    assert!(localized.len() >= 14, "{localized:?}");
    let attributes =
        regex::Regex::new("(?:aria-label|title|placeholder)=\"[^\"]* / [^\"]*\"").unwrap();
    assert_eq!(
        attributes.find_iter(&html).count() + 4,
        localized.len(),
        "each bilingual attribute and each of the four tier options is listed"
    );
    for language in ["ja", "en"] {
        let page = shown(language, Host::default());
        for entry in &localized {
            let (id, name) = (entry[0].as_str().unwrap(), entry[1].as_str().unwrap());
            let rendered = if name == "text" {
                page.text(id)
            } else {
                page.element(id).attrs[name].clone()
            };
            assert!(
                !rendered.contains(" / ") && !rendered.is_empty(),
                "{id} {name}: {rendered}"
            );
        }
    }
}

// ---- Rules of this module that the old script did not have ----

/// A render is complete on its own: dropping any number of earlier renders
/// (the send queue keeps only the newest) leads to the same page.
#[test]
fn any_render_alone_brings_a_fresh_page_to_the_same_state() {
    let mut page = shown(
        "ja",
        Host {
            mode: "ask",
            ..Host::default()
        },
    );
    page.state(
        json!({"grants": [grant(GRANT_ID, "https://example.com", 1)], "clients": two_clients()}),
    );
    page.presenter.picked(
        "/picked",
        Some("picked.id"),
        true,
        &["note / note".to_owned()],
    );
    page.presenter.setup_go("tier");
    page.state(json!({"settings": {"allowLoopback": true}}));
    page.language("en");
    let mut fresh = Page::new("ja");
    fresh.apply(&page.last);
    for (id, element) in &page.elements {
        let other = fresh.element(id);
        assert_eq!(other.text, element.text, "{id}");
        assert_eq!(other.hidden, element.hidden, "{id}");
        assert_eq!(other.disabled, element.disabled, "{id}");
        assert_eq!(other.checked, element.checked, "{id}");
        assert_eq!(other.value, element.value, "{id}");
        assert_eq!(other.rows, element.rows, "{id}");
        assert_eq!(other.attrs, element.attrs, "{id}");
    }
    assert_eq!(fresh.lang, "en");
    assert_eq!(fresh.focused, ["operation-mode"]);
    assert_eq!(fresh.value("desktop-app-path"), "/picked");
}

#[test]
fn bilingual_text_is_split_at_the_first_separator_only() {
    assert_eq!(localize(Language::Japanese, "あ / a / b"), "あ");
    assert_eq!(localize(Language::English, "あ / a / b"), "a / b");
    assert_eq!(localize(Language::English, "plain"), "plain");
    assert_eq!(
        localize(Language::Japanese, "オフ / off（要求 on / requested on）"),
        "オフ（要求 on）"
    );
    assert_eq!(
        localize(Language::English, "オフ / off（要求 on / requested on）"),
        "off (requested on)"
    );
    assert_eq!(Language::from_tag("JA-jp"), Language::Japanese);
    assert_eq!(Language::from_tag("jaz"), Language::English);
    assert_eq!(Language::from_tag(""), Language::English);
}
