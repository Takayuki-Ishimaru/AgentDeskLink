//! The save flows and message handling of the panel against `FakeVsCode`.
//! They replace the panel tests of `tests/extension/contract.test.cjs`; each
//! test names the ones it replaces. What a render shows for a given state is
//! `panel_render::tests`; the script itself runs in `tests/panel_webview.rs`.

use super::*;
use crate::extension_host::{
    host::StateScope,
    runtime,
    settings::{DEFAULTS_STATE, KEY_NAMES},
    testing::{Answer, Call, FakeVsCode},
};
use std::{fs, path::Path, time::Instant};

struct Harness {
    fake: Arc<FakeVsCode>,
    context: Arc<Context>,
    storage: tempfile::TempDir,
    preparing: bool,
}

#[derive(Clone, Copy)]
struct Options {
    trusted: bool,
    empty: bool,
    language: &'static str,
    /// Leave the start-up work undone (no operation control, no verified
    /// runtime), so a definition that is being resolved never finishes.
    preparing: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            trusted: true,
            empty: false,
            language: "en",
            preparing: false,
        }
    }
}

const RESOURCES: &str = "vscode-resource://media";

impl Harness {
    fn new(settings: &[(&str, Value)]) -> Self {
        Self::with(settings, Options::default())
    }

    fn with(settings: &[(&str, Value)], options: Options) -> Self {
        let fake = FakeVsCode::new();
        for key in KEY_NAMES {
            fake.declare(key, Value::Null);
        }
        // The restrictive defaults of an old workspace: nothing is granted
        // that a test did not set.
        fake.set_memento(StateScope::Workspace, DEFAULTS_STATE, json!("legacy"));
        fake.set_memento(StateScope::Global, DEFAULTS_STATE, json!("fresh"));
        for (key, value) in settings {
            fake.user_sets(key, value.clone(), ConfigTarget::Workspace);
        }
        if !options.trusted {
            fake.set_trusted(false);
        }
        if options.empty {
            fake.set_folders(&[]);
        }
        let storage = tempfile::tempdir().unwrap();
        let storage_path = storage.path().canonicalize().unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = storage_path.to_string_lossy().into_owned();
            init.extension_path = storage_path
                .join("extension")
                .to_string_lossy()
                .into_owned();
            init.platform = runtime::platform().to_owned();
            init.language = options.language.to_owned();
        });
        browser::set_detector_for_test(&context, |_, _| Ok(browser::Discovery::default()));
        settings::start(&context);
        provider::start(&context);
        start(&context);
        if options.preparing {
            runtime::set_for_test(&context, None);
        } else {
            control::start_for_test(&context);
            runtime::set_for_test(&context, Some(Err("no bundle in this test".to_owned())));
        }
        let harness = Self {
            fake,
            context,
            storage,
            preparing: options.preparing,
        };
        harness.fake.take_calls();
        harness
    }

    /// `panel.open`; returns the HTML.
    fn open(&self) -> String {
        let reply = open(
            &self.context,
            &json!({"cspSource": RESOURCES, "resources": {
                "css": format!("{RESOURCES}/settings.css"),
                "js": format!("{RESOURCES}/settings.js"),
                "brand": format!("{RESOURCES}/brand-mark.png"),
            }}),
            &Cancel::new(),
        )
        .unwrap();
        self.send(json!({"type": "ready", "state": null}));
        reply["html"].as_str().unwrap().to_owned()
    }

    /// Everything the message started has finished and was published.
    fn settle(&self) {
        for lane in [
            Lane::PanelSave,
            Lane::Misc,
            Lane::Control,
            Lane::Clients,
            Lane::Updates,
            Lane::PanelSave,
            Lane::Panel,
        ] {
            self.context.lanes.flush(lane);
        }
        if !self.preparing {
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.context.state.with(|host| host.panel.refresh.running) {
                assert!(Instant::now() < deadline, "the MCP refresh did not end");
                thread::sleep(Duration::from_millis(2));
            }
        }
        self.context.lanes.flush(Lane::Panel);
    }

    /// One message from the webview, handled to the end.
    fn send(&self, value: Value) {
        message(&self.context, value);
        self.settle();
    }

    fn writes(&self) -> Vec<(String, Value, ConfigTarget)> {
        self.fake
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::ConfigUpdate { key, value, target } => Some((key, value, target)),
                _ => None,
            })
            .collect()
    }

    fn renders(&self) -> Vec<Value> {
        self.fake
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::PanelPost(render) => Some(render),
                _ => None,
            })
            .collect()
    }

    fn last(&self) -> Value {
        self.renders().pop().expect("a render was posted")
    }

    /// A field of the newest render's plain instruction for an element.
    fn field(&self, id: &str, field: &str) -> Value {
        instruction(&self.last(), id, field)
    }

    fn text(&self, id: &str) -> String {
        self.field(id, "text").as_str().unwrap_or("").to_owned()
    }

    /// The one-shot instructions of the newest render for an element.
    fn once(&self, id: &str) -> Vec<Value> {
        self.last()["ops"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|op| op["id"] == id && op.get("rev").is_some())
            .cloned()
            .collect()
    }

    fn setting(&self, key: &str) -> Value {
        self.fake.snapshot().config[key].value.clone()
    }

    /// A file that passes as an application on this platform.
    fn fake_app(&self, name: &str) -> String {
        let file = self
            .storage
            .path()
            .canonicalize()
            .unwrap()
            .join(format!("{name}.exe"));
        fs::write(&file, "app").unwrap();
        make_executable(&file, true);
        // Without the verbatim prefix of Windows' canonical paths.
        let text = file.to_string_lossy().into_owned();
        text.strip_prefix(r"\\?\")
            .map(str::to_owned)
            .unwrap_or(text)
    }
}

fn make_executable(file: &Path, executable: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = (file, executable);
}

fn instruction(render: &Value, id: &str, field: &str) -> Value {
    render["ops"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|op| op["id"] == id && op.get("rev").is_none())
        .find_map(|op| op.get(field).cloned())
        .unwrap_or(Value::Null)
}

const WORKSPACE: ConfigTarget = ConfigTarget::Workspace;
const GLOBAL: ConfigTarget = ConfigTarget::Global;

fn write(key: &str, value: Value, target: ConfigTarget) -> (String, Value, ConfigTarget) {
    (key.to_owned(), value, target)
}

/// Replaces: 'panel saves workspace and user scopes, validates messages and
/// provides CSP' and 'language picker starts from vscode.env.language and
/// keeps the nonce CSP'.
#[test]
fn the_panel_saves_workspace_and_user_scopes_validates_messages_and_provides_a_csp() {
    let h = Harness::new(&[]);
    let html = h.open();
    assert!(html.contains("Content-Security-Policy"));
    assert!(html.contains("default-src 'none'"));
    let nonce = regex::Regex::new("script-src 'nonce-([A-Za-z0-9+/]{22}==)'").unwrap();
    let first = nonce.captures(&html).expect("a nonce CSP")[1].to_owned();
    assert!(html.contains(&format!(
        "<script nonce=\"{first}\" src=\"{RESOURCES}/settings.js\">"
    )));
    assert!(html.starts_with("<!DOCTYPE html><html lang=\"en\" data-runtime-profile=\"native\">"));
    assert!(html.contains("id=\"ui-language\""));
    assert!(html.contains("data-i18n-ja") && html.contains("data-i18n-en"));
    let option = regex::Regex::new("(?s)<option[^>]*>(.*?)</option>").unwrap();
    assert!(
        option
            .captures_iter(&html)
            .all(|found| !found[1].contains("<span"))
    );
    let again = h.open();
    assert_ne!(
        nonce.captures(&again).unwrap()[1],
        first,
        "every view gets its own nonce"
    );
    let japanese = Harness::with(
        &[],
        Options {
            language: "ja-JP",
            ..Options::default()
        },
    );
    assert!(
        japanese
            .open()
            .starts_with("<!DOCTYPE html><html lang=\"ja\"")
    );
    assert_eq!(japanese.last()["lang"], "ja");

    h.send(json!({"type": "setEnabled", "enabled": true}));
    h.send(json!({"type": "setAutoUpdate", "enabled": false}));
    h.send(json!({"type": "setCheckForUpdates", "enabled": false}));
    assert_eq!(
        h.writes(),
        [
            write("enabled", json!(true), WORKSPACE),
            write("autoUpdate", json!(false), GLOBAL),
            write("checkForUpdates", json!(false), GLOBAL),
        ]
    );
    assert_eq!(
        h.field("check-updates", "disabled"),
        false,
        "the busy state ends with the save"
    );
    assert_eq!(h.field("enabled", "checked"), true);
    h.send(json!({"type": "checkForUpdates"}));
    assert_eq!(h.field("check-now", "disabled"), false);
    assert_eq!(h.field("check-now", "busy"), false);
    let count = h.writes().len();
    let posts = h.renders().len();
    for value in [
        json!(null),
        json!([]),
        json!("setEnabled"),
        json!({"type": "setEnabled", "enabled": "false"}),
        json!({"type": "setAutoUpdate", "enabled": 1}),
        json!({"type": "setAllowLoopback", "enabled": "true"}),
        json!({"type": "setBrowserResourceOrigins", "origins": [null]}),
        json!({"type": "setBrowserOrigins", "origins": "https://example.com"}),
        json!({"type": "setSessionIdleMinutes", "minutes": null}),
        json!({"type": "setOperationMode", "mode": "everything"}),
        json!({"type": "revokeSiteGrant", "id": "not-a-grant-id"}),
        json!({"type": "ui.language", "language": "fr"}),
        json!({"type": "unknown"}),
        json!({"type": "x".repeat(41)}),
    ] {
        h.send(value);
    }
    assert_eq!(h.writes().len(), count);
    assert_eq!(
        h.renders().len(),
        posts,
        "a refused message does not even render"
    );
}

/// Replaces: 'panel saves normalized browser origins through workspace
/// permission validation'. The add and remove messages of the generic script
/// build the list here.
#[test]
fn the_panel_saves_normalized_browser_origins_through_permission_validation() {
    let h = Harness::new(&[("browserOrigins", json!([]))]);
    h.open();
    h.send(json!({"type": "setBrowserOrigins", "origins": ["https://Example.com/", "https://example.com"]}));
    assert_eq!(
        h.writes(),
        [write(
            "browserOrigins",
            json!(["https://example.com"]),
            WORKSPACE
        )]
    );
    let rows = h.field("origins-list", "rows");
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["cells"][0]["text"], "https://example.com");
    let count = h.writes().len();
    h.send(json!({"type": "setBrowserOrigins", "origins": ["https://example.com/path"]}));
    assert_eq!(
        h.writes().len(),
        count,
        "an invalid origin is rejected before persistence"
    );
    let error = h.text("origins-error");
    assert!(
        error.contains("Failed to save browser origins: Invalid request."),
        "{error}"
    );
    assert_eq!(h.field("origin-add", "disabled"), false);

    // What the webview sends: one origin to add or to remove.
    h.send(json!({"type": "addBrowserOrigin", "origin": "  https://Second.example/  "}));
    assert_eq!(
        h.writes().last().unwrap(),
        &write(
            "browserOrigins",
            json!(["https://example.com", "https://second.example"]),
            WORKSPACE
        )
    );
    assert_eq!(
        h.text("origins-error"),
        "",
        "a successful save clears the error"
    );
    assert_eq!(
        h.once("origin-input"),
        [
            json!({"id": "origin-input", "rev": h.once("origin-input")[0]["rev"], "value": "", "if": "https://Second.example/"})
        ],
        "the accepted text is removed from the input, and only that text"
    );
    let count = h.writes().len();
    h.send(json!({"type": "addBrowserOrigin", "origin": "   "}));
    h.send(json!({"type": "addBrowserOrigin", "origin": "https://bad.example/path"}));
    assert_eq!(h.writes().len(), count);
    assert!(
        h.text("origins-error")
            .contains("Failed to save browser origins")
    );
    assert!(
        h.once("origin-input").len() <= 1,
        "a rejected text is not removed from the input"
    );
    h.send(json!({"type": "removeBrowserOrigin", "origin": "https://example.com"}));
    h.send(json!({"type": "removeBrowserOrigin", "origin": "https://second.example"}));
    assert_eq!(
        h.writes()[count..],
        [
            write(
                "browserOrigins",
                json!(["https://second.example"]),
                WORKSPACE
            ),
            write("browserOrigins", json!([]), WORKSPACE),
        ],
        "two quick removals do not undo each other"
    );
    assert_eq!(h.setting("browserOrigins"), json!([]));
}

/// Replaces: 'panel saves exact resource origins and trusted boolean grants
/// with default-deny env transport' (what reaches the server's environment
/// is the provider's test).
#[test]
fn the_panel_saves_exact_resource_origins_and_boolean_grants() {
    let h = Harness::new(&[
        ("enabled", json!(true)),
        ("browserOrigins", json!([])),
        ("browserResourceOrigins", json!([])),
        ("allowLoopback", json!(false)),
        ("allowPrivateNetwork", json!(false)),
        ("allowPersonalData", json!(false)),
    ]);
    h.open();
    h.send(json!({"type": "setBrowserResourceOrigins", "origins": ["https://CDN.example/", "https://cdn.example"]}));
    assert_eq!(
        h.writes(),
        [write(
            "browserResourceOrigins",
            json!(["https://cdn.example"]),
            WORKSPACE
        )]
    );
    h.send(json!({"type": "setBrowserResourceOrigins", "origins": ["https://cdn.example/path"]}));
    assert_eq!(h.writes().len(), 1, "paths are rejected before persistence");
    assert!(
        h.text("origins-error")
            .contains("Failed to save browserResourceOrigins")
    );
    h.send(json!({"type": "addBrowserResourceOrigin", "origin": "https://img.example"}));
    h.send(json!({"type": "removeBrowserResourceOrigin", "origin": "https://cdn.example"}));
    h.send(json!({"type": "setAllowLoopback", "enabled": true}));
    h.send(json!({"type": "setAllowPrivateNetwork", "enabled": true}));
    h.send(json!({"type": "setAllowPersonalData", "enabled": true}));
    h.send(json!({"type": "setAllowAllBrowserOrigins", "enabled": true}));
    h.send(json!({"type": "setAllowAllApplications", "enabled": false}));
    assert_eq!(
        h.writes()[1..],
        [
            write(
                "browserResourceOrigins",
                json!(["https://cdn.example", "https://img.example"]),
                WORKSPACE
            ),
            write(
                "browserResourceOrigins",
                json!(["https://img.example"]),
                WORKSPACE
            ),
            write("allowLoopback", json!(true), WORKSPACE),
            write("allowPrivateNetwork", json!(true), WORKSPACE),
            write("allowPersonalData", json!(true), WORKSPACE),
            write("allowAllBrowserOrigins", json!(true), WORKSPACE),
            write("allowAllApplications", json!(false), WORKSPACE),
        ]
    );
    assert_eq!(h.text("origins-error"), "");
    assert_eq!(h.field("allow-loopback", "checked"), true);
    assert_eq!(h.field("allow-loopback", "disabled"), false);
    assert_eq!(
        h.once("grants-details").len(),
        1,
        "an elevated grant opens the group that holds its toggle"
    );
}

/// Replaces: 'panel saves the bounded session idle timeout as a workspace
/// runtime setting'.
#[test]
fn the_panel_saves_the_bounded_idle_timeout_as_a_workspace_setting() {
    let h = Harness::new(&[("sessionIdleMinutes", json!(15))]);
    h.open();
    h.send(json!({"type": "setSessionIdleMinutes", "minutes": 30}));
    assert_eq!(
        h.writes(),
        [write("sessionIdleMinutes", json!(30), WORKSPACE)]
    );
    assert_eq!(h.field("session-idle-minutes", "value"), "30");
    for minutes in [json!(60.5), json!(0), json!(61), json!(-1)] {
        h.send(json!({"type": "setSessionIdleMinutes", "minutes": minutes}));
        assert_eq!(
            h.writes().len(),
            1,
            "{minutes} is rejected before persistence"
        );
        let error = h.text("runtime-settings-error");
        assert!(
            error
                .contains("Invalid runtime setting: Enter a whole number of minutes from 1 to 60."),
            "{error}"
        );
    }
    assert_eq!(
        h.once("advanced-details").len(),
        1,
        "the error is not hidden in a collapsed group"
    );
    h.send(json!({"type": "setSessionIdleMinutes", "minutes": 1}));
    assert_eq!(h.text("runtime-settings-error"), "");
    assert_eq!(h.field("session-idle-minutes", "disabled"), false);
}

/// Replaces: 'panel validates and normalizes headless/proxy runtime settings
/// without exposing proxy credentials'.
#[test]
fn the_panel_normalizes_headless_and_proxy_settings_and_never_shows_proxy_credentials() {
    let h = Harness::new(&[
        ("browserHeadless", json!(true)),
        ("browserProxyServer", json!("")),
    ]);
    h.open();
    h.send(json!({"type": "setBrowserHeadless", "enabled": false}));
    h.send(json!({"type": "setBrowserProxyServer", "proxy": "https://Proxy.Example:8443/"}));
    h.send(json!({"type": "setBrowserProxyConnectByHostname", "enabled": true}));
    assert_eq!(
        h.writes(),
        [
            write("browserHeadless", json!(false), WORKSPACE),
            write(
                "browserProxyServer",
                json!("https://proxy.example:8443"),
                WORKSPACE
            ),
            write("browserProxyConnectByHostname", json!(true), WORKSPACE),
        ]
    );
    assert_eq!(
        h.text("session-idle-effective"),
        "Effective: 15 minutes; headful; proxy: https://proxy.example:8443 (CONNECT by hostname)"
    );
    h.send(
        json!({"type": "setBrowserProxyServer", "proxy": "http://user:secret@proxy.example:8080"}),
    );
    assert_eq!(
        h.writes().len(),
        3,
        "credential-bearing proxy URLs are rejected"
    );
    assert!(
        h.text("runtime-settings-error")
            .contains("Invalid runtime setting")
    );
    for render in h.renders() {
        assert!(
            !render.to_string().contains("secret"),
            "proxy credentials never reach the webview"
        );
    }
    // A saved value with credentials (a hand-edited settings.json) is not
    // sent to the webview either; the panel says that the settings need repair.
    let saved = Harness::new(&[(
        "browserProxyServer",
        json!("http://user:secret@proxy.example:8080"),
    )]);
    saved.open();
    for render in saved.renders() {
        assert!(!render.to_string().contains("secret"));
    }
    assert_eq!(
        saved.text("runtime-settings-error"),
        "Saved runtime settings are invalid. Update the values to repair them."
    );
    assert_eq!(saved.field("browser-proxy-server", "value"), "");
    assert_eq!(saved.once("advanced-details").len(), 1);
    saved.send(json!({"type": "setBrowserProxyServer", "proxy": ""}));
    assert_eq!(
        saved.text("runtime-settings-error"),
        "",
        "a valid save repairs it"
    );
}

fn allow_all_text(message: &UiMessage) -> String {
    format!(
        "{}\n{}",
        message.text,
        message.detail.clone().unwrap_or_default()
    )
}

/// Replaces: 'permission tier can move directly from legacy all to standard
/// and confirms all in the native host' and 'allow all lists what becomes
/// possible without approval and Cancel keeps the previous tier'.
#[test]
fn a_tier_change_writes_its_plan_and_all_operations_needs_a_confirmation_that_can_be_cancelled() {
    let h = Harness::new(&[
        ("enabled", json!(true)),
        ("allowAllOperations", json!(true)),
        ("operationMode", json!("read_only")),
    ]);
    h.open();
    h.send(json!({"type": "setOperationMode", "mode": "standard"}));
    assert_eq!(
        h.writes(),
        [
            write("allowAllOperations", json!(false), WORKSPACE),
            write("allowPhysicalInput", json!(false), WORKSPACE),
            write("operationMode", json!("standard"), WORKSPACE),
        ]
    );
    assert_eq!(h.field("operation-mode", "value"), "standard");
    assert_eq!(h.field("operation-mode", "disabled"), false);
    assert_eq!(h.text("operation-mode-error"), "");
    h.send(json!({"type": "setOperationMode", "mode": "ask"}));
    assert_eq!(
        h.writes()[3..],
        [
            write("allowAllOperations", json!(false), WORKSPACE),
            write("allowPhysicalInput", json!(false), WORKSPACE),
            write("allowAllApplications", json!(false), WORKSPACE),
            write("operationMode", json!("ask"), WORKSPACE),
        ],
        "ask also ends the all-applications grant"
    );
    assert!(
        !h.fake
            .calls()
            .iter()
            .any(|call| matches!(call, Call::UiMessage(_))),
        "a limited tier needs no confirmation"
    );

    // All operations: the modal lists what becomes possible; accepting writes.
    let all = Harness::new(&[
        ("allowAllOperations", json!(false)),
        ("operationMode", json!("standard")),
    ]);
    all.open();
    all.fake.answer_message(Answer::Pick(ALLOW_ALL.into()));
    all.send(json!({"type": "setOperationMode", "mode": "all"}));
    assert_eq!(
        all.writes(),
        [write("allowAllOperations", json!(true), WORKSPACE)]
    );
    let modal = all
        .fake
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::UiMessage(message) => Some(message),
            _ => None,
        })
        .expect("the confirmation was shown");
    assert!(modal.modal);
    assert_eq!(modal.level, Level::Warning);
    assert_eq!(modal.items.len(), 1);
    assert_eq!(modal.items[0].title, "すべて許可 / Allow all");
    assert!(!modal.items[0].close, "closing the dialog is not consent");
    let text = allow_all_text(&modal);
    for needle in [
        "フォームの送信",
        "Submit forms",
        "注文・購入・支払い・送金",
        "orders, purchases, payments and transfers",
        "削除・送信・解約・アップロード",
        "delete, send, cancel an account, upload",
        "パスワードや認証情報",
        "passwords and credentials",
        "POST / PUT / DELETE",
        "ファイルのダウンロード",
        "file downloads",
        "座標指定のクリック",
        "Click at coordinates",
        "デスクトップアプリのすべてのコントロール",
        "every control of the configured desktop app",
        "許可した origin とアプリ",
        "granted origins and app",
        "保護領域",
        "protected regions",
        "緊急停止",
        "emergency stop",
        "未対応",
        "not supported",
        "キャンセルすると",
        "Cancel keeps your current permission tier",
    ] {
        assert!(text.contains(needle), "{needle}");
    }

    // Cancel (the dialog closed without the button): nothing is written.
    for answer in [Answer::Dismiss, Answer::Fail(RpcError::cancelled())] {
        let failed = matches!(answer, Answer::Fail(_));
        let cancel = Harness::new(&[
            ("enabled", json!(true)),
            ("allowAllOperations", json!(false)),
            ("operationMode", json!("standard")),
        ]);
        cancel.open();
        cancel.fake.answer_message(answer);
        cancel.send(json!({"type": "setOperationMode", "mode": "all"}));
        let dialogs = cancel
            .fake
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::UiMessage(message) if message.modal))
            .count();
        assert_eq!(dialogs, 1, "the dialog was shown");
        assert!(cancel.writes().is_empty(), "cancelling writes nothing");
        assert_eq!(cancel.setting("operationMode"), "standard");
        assert_eq!(cancel.setting("allowAllOperations"), false);
        assert_eq!(cancel.field("operation-mode", "value"), "standard");
        assert_eq!(
            cancel.field("operation-mode", "disabled"),
            false,
            "the busy state ends"
        );
        assert_eq!(
            cancel.text("operation-mode-error").is_empty(),
            !failed,
            "a dismissed dialog is not an error; a failed one is reported"
        );
    }
}

/// Replaces: 'untrusted or empty panel refuses workspace writes and saving
/// failure is surfaced'.
#[test]
fn an_untrusted_or_empty_window_refuses_workspace_writes_and_a_failed_save_is_shown() {
    for options in [
        Options {
            trusted: false,
            ..Options::default()
        },
        Options {
            empty: true,
            ..Options::default()
        },
    ] {
        let h = Harness::with(&[], options);
        h.open();
        for (message, line, part) in [
            (
                json!({"type": "setEnabled", "enabled": true}),
                "enabled-error",
                "Open a trusted folder to save workspace settings.",
            ),
            (
                json!({"type": "setBrowserOrigins", "origins": ["https://example.com"]}),
                "origins-error",
                "Open a trusted workspace to save origins.",
            ),
            (
                json!({"type": "addBrowserOrigin", "origin": "https://example.com"}),
                "origins-error",
                "Open a trusted workspace to save origins.",
            ),
            (
                json!({"type": "setAllowLoopback", "enabled": true}),
                "origins-error",
                "Open a trusted workspace to save grants.",
            ),
            (
                json!({"type": "addBrowserResourceOrigin", "origin": "https://example.com"}),
                "origins-error",
                "Open a trusted workspace to save grants.",
            ),
            (
                json!({"type": "setSessionIdleMinutes", "minutes": 20}),
                "runtime-settings-error",
                "Open a trusted workspace to save this setting.",
            ),
            (
                json!({"type": "setOperationMode", "mode": "standard"}),
                "operation-mode-error",
                "Open a trusted workspace to change this.",
            ),
            (
                json!({"type": "setOperationMode", "mode": "all"}),
                "operation-mode-error",
                "Open a trusted workspace to change this.",
            ),
        ] {
            h.send(message.clone());
            assert!(h.writes().is_empty(), "{message}");
            assert_eq!(h.text(line), part, "{message}");
        }
        assert!(
            !h.fake
                .calls()
                .iter()
                .any(|call| matches!(call, Call::UiMessage(_))),
            "and no confirmation is asked for"
        );
        // User settings and the emergency stop do not depend on the workspace.
        h.send(json!({"type": "setAutoUpdate", "enabled": false}));
        assert_eq!(h.writes(), [write("autoUpdate", json!(false), GLOBAL)]);
        h.send(json!({"type": "emergencyStop"}));
        assert!(control::stopped(&h.context));
        assert_eq!(h.field("resume-operations", "hidden"), false);
    }

    let h = Harness::new(&[]);
    h.open();
    h.fake
        .fail_next("config.update", RpcError::failed("read-only settings"));
    h.send(json!({"type": "setEnabled", "enabled": true}));
    assert_eq!(
        h.text("enabled-error"),
        "Failed to save setting (enabled): read-only settings"
    );
    assert_eq!(
        h.field("enabled", "checked"),
        false,
        "the saved state is shown again"
    );
    assert_eq!(h.field("enabled", "disabled"), false);
    let deadline = Instant::now() + Duration::from_secs(10);
    let notified = loop {
        let toast = h.fake.calls().into_iter().find_map(|call| match call {
            Call::UiMessage(message) if !message.modal => Some(message),
            _ => None,
        });
        if toast.is_some() || Instant::now() > deadline {
            break toast;
        }
        thread::sleep(Duration::from_millis(5));
    };
    let notified = notified.expect("the failure is also a notification");
    assert_eq!(notified.level, Level::Error);
    assert!(
        notified
            .text
            .contains("設定の保存に失敗しました / Failed to save setting (enabled)")
    );
    assert!(
        h.fake
            .logs()
            .iter()
            .any(|line| line.contains("save failed enabled"))
    );
    // The next successful save clears the line.
    h.send(json!({"type": "setEnabled", "enabled": true}));
    assert_eq!(h.text("enabled-error"), "");
    assert_eq!(h.field("enabled", "checked"), true);
    // A failed user-scope save has its own line.
    h.fake
        .fail_next("config.update", RpcError::failed("disk full"));
    h.send(json!({"type": "setAutoUpdate", "enabled": true}));
    assert_eq!(
        h.text("global-error"),
        "Failed to save setting (autoUpdate): disk full"
    );
    assert_eq!(h.text("enabled-error"), "");
}

fn desktop_writes(h: &Harness) -> Vec<(String, Value, ConfigTarget)> {
    h.writes()
        .into_iter()
        .filter(|(key, _, _)| key.starts_with("desktopApp"))
        .collect()
}

/// Replaces: 'the desktop app pair is validated, written as trusted
/// workspace settings (path first, ID first when clearing) and echoed to the
/// webview'.
#[test]
fn the_desktop_pair_is_validated_and_written_path_first_and_id_first_when_clearing() {
    let h = Harness::new(&[]);
    h.open();
    let file = h.fake_app("tool");
    h.send(json!({"type": "setDesktopApp", "appId": " my-tool ", "appPath": format!(" {file} ")}));
    assert_eq!(
        desktop_writes(&h),
        [
            write("desktopAppPath", json!(file), WORKSPACE),
            write("desktopAppId", json!("my-tool"), WORKSPACE),
        ],
        "the id never exists without a path"
    );
    assert_eq!(h.field("desktop-app-id", "value"), "my-tool");
    assert_eq!(h.field("desktop-app-path", "value"), file);
    assert_eq!(h.text("desktop-error"), "");
    assert_eq!(h.text("desktop-state"), "my-tool");
    assert_eq!(h.field("desktop-save", "disabled"), false);
    assert!(!h.text("desktop-os-hint").is_empty());
    h.fake.take_calls();
    h.send(json!({"type": "clearDesktopApp"}));
    assert_eq!(
        desktop_writes(&h),
        [
            write("desktopAppId", json!(""), WORKSPACE),
            write("desktopAppPath", json!(""), WORKSPACE),
        ],
        "clearing removes the id first"
    );
    for id in ["desktop-app-id", "desktop-app-path"] {
        let once = h.once(id);
        assert_eq!(once.len(), 1, "{id} is emptied by a one-shot");
        assert_eq!(once[0]["value"], "");
        assert_eq!(once[0]["keep"], true);
    }
    // The old message of the Clear button is still understood.
    h.send(json!({"type": "setDesktopApp", "appId": "my-tool", "appPath": file}));
    h.fake.take_calls();
    h.send(json!({"type": "setDesktopApp", "appId": "", "appPath": ""}));
    assert_eq!(desktop_writes(&h)[0].0, "desktopAppId");
    assert_eq!(desktop_writes(&h).len(), 2);

    let missing = format!("{file}.missing.exe");
    let long = "a".repeat(129);
    for (app_id, app_path, expected) in [
        ("x", "", "both"),
        ("", file.as_str(), "both"),
        ("*", file.as_str(), "Wildcards"),
        ("x", "relative/tool", "absolute"),
        ("x", missing.as_str(), "not"),
        (long.as_str(), file.as_str(), "128"),
        ("a\nb", file.as_str(), "one line"),
    ] {
        let before = h.writes().len();
        h.send(json!({"type": "setDesktopApp", "appId": app_id, "appPath": app_path}));
        assert_eq!(h.writes().len(), before, "{app_id:?} {app_path:?}");
        assert!(
            h.text("desktop-error").contains(expected),
            "{app_id:?}: {}",
            h.text("desktop-error")
        );
        assert_eq!(h.field("desktop-save", "disabled"), false);
    }
    assert_eq!(
        h.once("desktop-details").len(),
        1,
        "the error opens the group it is shown in"
    );
    let before = h.writes().len();
    h.send(json!({"type": "setDesktopApp", "appId": 7, "appPath": file}));
    h.send(json!({"type": "setDesktopApp", "appId": "x"}));
    assert_eq!(h.writes().len(), before, "malformed messages are ignored");

    for options in [
        Options {
            trusted: false,
            ..Options::default()
        },
        Options {
            empty: true,
            ..Options::default()
        },
    ] {
        let u = Harness::with(&[], options);
        u.open();
        let file = u.fake_app("tool");
        u.send(json!({"type": "setDesktopApp", "appId": "x", "appPath": file}));
        u.send(json!({"type": "clearDesktopApp"}));
        u.send(json!({"type": "setAllowPhysicalInput", "enabled": true}));
        u.send(json!({"type": "setAllowUnredactedImages", "enabled": true}));
        assert!(
            u.writes().is_empty(),
            "untrusted or folderless windows save nothing"
        );
        assert!(u.text("desktop-error").contains("trusted"));
        u.send(json!({"type": "browseDesktopApp"}));
        assert!(
            !u.fake
                .calls()
                .iter()
                .any(|call| matches!(call, Call::UiOpenDialog(_))),
            "and open no file dialog"
        );
        assert!(
            u.text("desktop-error")
                .contains("Open a trusted workspace to choose an app.")
        );
    }
}

/// Replaces: 'a failing save of the desktop app is reported next to the
/// desktop controls'.
#[test]
fn a_failing_save_of_the_desktop_app_is_reported_next_to_the_desktop_controls() {
    let h = Harness::new(&[]);
    h.open();
    let file = h.fake_app("tool");
    h.fake
        .fail_next("config.update", RpcError::failed("read-only settings"));
    h.send(json!({"type": "setDesktopApp", "appId": "x", "appPath": file}));
    let error = h.text("desktop-error");
    assert!(
        error.ends_with("Failed to save the desktop app: read-only settings"),
        "{error}"
    );
    assert_eq!(h.field("desktop-save", "disabled"), false);
    assert_eq!(
        h.writes().len(),
        1,
        "the id is not written after the path failed"
    );
    assert_eq!(h.setting("desktopAppId"), Value::Null);
    h.fake
        .fail_next("config.update", RpcError::failed("read-only settings"));
    h.send(json!({"type": "setAllowPhysicalInput", "enabled": true}));
    assert!(
        h.text("desktop-error")
            .contains("Failed to save allowPhysicalInput: read-only settings")
    );
    assert_eq!(h.text("origins-error"), "");
}

/// Replaces: 'physical input and unredacted images are separate trusted
/// workspace toggles with strict message validation'.
#[test]
fn physical_input_and_window_images_are_separate_toggles_and_images_need_a_verified_target() {
    let h = Harness::new(&[]);
    h.open();
    h.send(json!({"type": "setAllowPhysicalInput", "enabled": true}));
    assert_eq!(
        h.writes(),
        [write("allowPhysicalInput", json!(true), WORKSPACE)]
    );
    assert_eq!(h.field("allow-physical-input", "checked"), true);
    // Window images are only granted for an application the runtime verified.
    h.send(json!({"type": "setAllowUnredactedImages", "enabled": true}));
    assert_eq!(
        h.writes().len(),
        1,
        "no verified desktop target, so nothing is saved"
    );
    let error = h.text("desktop-error");
    assert!(
        error.contains(
            "Window images require a supported desktop helper and a valid configured app."
        ),
        "{error}"
    );
    assert_eq!(h.field("allow-unredacted-images", "checked"), false);
    for enabled in [json!("true"), json!(1), json!(null)] {
        h.send(json!({"type": "setAllowPhysicalInput", "enabled": enabled}));
        h.send(json!({"type": "setAllowUnredactedImages", "enabled": enabled}));
    }
    h.send(json!({"type": "setAllowPhysicalInput"}));
    assert_eq!(h.writes().len(), 1);
    h.fake
        .user_sets("allowUnredactedImages", json!(true), WORKSPACE);
    h.send(json!({"type": "setAllowPhysicalInput", "enabled": false}));
    assert_eq!(h.setting("allowPhysicalInput"), false);
    assert_eq!(
        h.setting("allowUnredactedImages"),
        true,
        "the toggles are independent"
    );
    h.send(json!({"type": "setAllowUnredactedImages", "enabled": false}));
    assert_eq!(
        h.setting("allowUnredactedImages"),
        false,
        "a grant can always be withdrawn"
    );
    assert_eq!(h.text("desktop-error"), "");
}

/// Replaces: 'Browse fills the webview from the picked file and saves
/// nothing'. The fields are filled by one-shot instructions instead of the
/// old `desktopAppPicked` message.
#[test]
fn browse_fills_the_fields_from_the_picked_file_and_saves_nothing() {
    let h = Harness::new(&[]);
    h.open();
    let file = h.fake_app("picked");
    h.fake.answer_dialog(Answer::Pick(file.clone()));
    h.send(json!({"type": "browseDesktopApp"}));
    let dialog = h
        .fake
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::UiOpenDialog(dialog) => Some(dialog),
            _ => None,
        })
        .expect("the dialog was opened");
    let platform = runtime::platform();
    assert!(dialog.files);
    assert_eq!(dialog.folders, platform == "darwin");
    assert_eq!(
        dialog.title,
        "デスクトップアプリを選択 / Choose the desktop app"
    );
    assert_eq!(dialog.open_label, "選択 / Select");
    assert!(dialog.default_path.is_some());
    if platform == "win32" {
        assert_eq!(dialog.filters.values().next().unwrap(), &["exe".to_owned()]);
    } else {
        assert!(dialog.filters.is_empty());
    }
    let path = h.once("desktop-app-path");
    assert_eq!(path.len(), 1);
    assert_eq!(path[0]["value"], file);
    assert_eq!(path[0]["keep"], true, "the pick is an unsaved edit");
    assert!(path[0].get("if").is_none());
    let id = h.once("desktop-app-id");
    if platform == "darwin" {
        assert!(id.is_empty(), "no bundle, so no id is suggested");
    } else {
        assert_eq!(id[0]["value"], "picked");
        assert_eq!(id[0]["if"], "", "an id the user typed is kept");
        assert_eq!(id[0]["rev"], path[0]["rev"]);
    }
    assert!(
        !h.text("desktop-notice").is_empty(),
        "the notes of the pick are shown"
    );
    assert_eq!(h.text("desktop-error"), "");
    assert!(h.writes().is_empty(), "the user still has to press Save");
    // Saving ends the pick: its notes go, and its one-shots are not repeated.
    h.send(json!({"type": "setDesktopApp", "appId": "picked", "appPath": file}));
    assert!(h.once("desktop-app-path").is_empty());
    assert_eq!(h.text("desktop-notice"), "");
    assert_eq!(desktop_writes(&h).len(), 2);

    // Cancelling the dialog changes nothing.
    let renders = h.renders().len();
    h.fake.answer_dialog(Answer::Dismiss);
    h.send(json!({"type": "browseDesktopApp"}));
    assert!(h.once("desktop-app-path").is_empty());
    assert_eq!(h.renders().len(), renders);
    // An unsuitable pick is explained.
    let bad = h
        .storage
        .path()
        .canonicalize()
        .unwrap()
        .join(if platform == "win32" {
            "tool.lnk"
        } else {
            "notes.txt"
        });
    fs::write(&bad, "x").unwrap();
    make_executable(&bad, false);
    let bad = bad.to_string_lossy().into_owned();
    let bad = bad.strip_prefix(r"\\?\").unwrap_or(&bad).to_owned();
    h.fake.answer_dialog(Answer::Pick(bad));
    h.send(json!({"type": "browseDesktopApp"}));
    assert!(h.once("desktop-app-path").is_empty());
    assert!(
        !h.text("desktop-error").is_empty(),
        "an unsuitable pick is explained"
    );
    // A new webview starts from the saved values, not from an old pick.
    h.fake.answer_dialog(Answer::Pick(file));
    h.send(json!({"type": "browseDesktopApp"}));
    assert_eq!(h.once("desktop-app-path").len(), 1);
    h.send(json!({"type": "ready", "state": null}));
    assert!(h.once("desktop-app-path").is_empty());
    assert_eq!(h.text("desktop-notice"), "");
}

/// Replaces the host side of 'emergency stop posts immediately and stays
/// enabled despite trust lock and unrelated busy flags' and 'resume button
/// appears only while stopped and posts resumeOperations'
/// (`webview.test.cjs`).
#[test]
fn emergency_stop_and_resume_from_the_panel_change_the_control_state_and_the_render() {
    let h = Harness::new(&[("enabled", json!(true))]);
    h.open();
    assert!(!control::stopped(&h.context));
    assert_eq!(h.field("resume-operations", "hidden"), true);
    h.send(json!({"type": "emergencyStop"}));
    h.send(json!({"type": "emergencyStop"}));
    assert!(control::stopped(&h.context));
    assert_eq!(h.field("resume-operations", "hidden"), false);
    assert_eq!(h.field("stopped-status", "hidden"), false);
    assert_eq!(h.field("emergency-stop", "busy"), false);
    assert_eq!(
        h.text("ai-summary"),
        "Emergency stop is active. The AI cannot do anything until you resume operations."
    );
    assert_eq!(
        h.text("mcp-status"),
        "緊急停止中です。再開するまで新しい操作も実行されません。"
    );
    h.send(json!({"type": "resumeOperations"}));
    assert!(!control::stopped(&h.context));
    assert_eq!(h.field("resume-operations", "hidden"), true);
    assert_eq!(h.field("resume-operations", "disabled"), false);
    assert_eq!(h.text("global-error"), "");
    assert!(h.writes().is_empty(), "stop and resume are not settings");
}

/// Replaces the panel part of 'site grants end on settings, emergency stop,
/// folder and trust changes, by the clock and from the panel': a revoke of a
/// grant that no longer exists is explained, and nothing else can be asked
/// for. (Creating, using and ending grants is `approval::tests`.)
#[test]
fn revoking_a_grant_that_already_ended_is_explained() {
    let h = Harness::new(&[]);
    h.open();
    assert_eq!(h.field("site-grants", "hidden"), true);
    h.send(json!({"type": "revokeSiteGrant", "id": "0123abcd-0123-4abc-8def-0123456789ab"}));
    assert_eq!(
        h.text("global-error"),
        "Operation failed: この許可はすでに終了しています。 / That grant has already ended."
    );
    assert_eq!(h.field("site-grants", "hidden"), true);
    assert!(h.writes().is_empty());
    // The line clears with the next guarded action.
    h.send(json!({"type": "retryBrowserSetup"}));
    assert_eq!(h.text("global-error"), "");
    assert_eq!(
        h.field("browser-retry", "disabled").as_bool(),
        None,
        "the setup section is hidden"
    );
}

fn state_writes(h: &Harness) -> usize {
    h.fake
        .calls()
        .iter()
        .filter(|call| matches!(call, Call::ConfigUpdate { .. } | Call::StateUpdate { .. }))
        .count()
}

/// Replaces the three "posts nothing to the host" contracts of
/// `webview.test.cjs` ('language switch selects the host language, translates
/// dynamic text, and posts no host message', 'the summary is re-rendered when
/// the display language changes and posts nothing to the host', 'the
/// checklist can be dismissed, ... posting nothing') and the typed-origin
/// hint: these are presentation messages to the host now (design 4.1), and
/// the contract is that they change no setting and no stored state.
#[test]
fn presentation_messages_render_again_and_change_no_setting() {
    let h = Harness::with(
        &[("browserOrigins", json!(["https://example.com"]))],
        Options {
            language: "ja",
            ..Options::default()
        },
    );
    h.open();
    assert_eq!(h.last()["lang"], "ja");
    assert_eq!(
        h.text("ai-summary"),
        "このワークスペースでは MCP が無効です。AI は何もできません。"
    );
    assert_eq!(h.text("setup-progress"), "1/3 完了");
    h.fake.take_calls();
    h.send(json!({"type": "ui.language", "language": "en"}));
    assert_eq!(h.renders().len(), 1, "exactly one render answers");
    assert_eq!(h.last()["lang"], "en");
    assert_eq!(h.field("ui-language", "value"), "en");
    assert_eq!(
        h.text("ai-summary"),
        "MCP is off in this workspace, so the AI can do nothing."
    );
    assert_eq!(h.text("setup-progress"), "1 of 3 done");
    h.send(json!({"type": "ui.originInput", "origin": "http://localhost:3000"}));
    assert_eq!(h.field("loopback-suggestion", "hidden"), false);
    assert_eq!(
        h.field("allow-loopback", "checked"),
        false,
        "a suggestion grants nothing"
    );
    assert_eq!(h.once("grants-details").len(), 1);
    assert!(
        instruction(&h.last(), "origin-input", "value").is_null(),
        "typed text is never overwritten"
    );
    h.send(json!({"type": "ui.originInput", "origin": "https://example.org"}));
    assert_eq!(h.field("loopback-suggestion", "hidden"), true);
    h.send(json!({"type": "ui.setupDismiss"}));
    assert_eq!(h.field("setup-checklist", "hidden"), true);
    assert_eq!(h.field("setup-reopen", "hidden"), false);
    assert_eq!(h.last()["persist"], json!({"setupDismissed": true}));
    assert_eq!(h.once("setup-reopen")[0]["focus"], true);
    h.send(json!({"type": "ui.setupReopen"}));
    assert_eq!(h.field("setup-checklist", "hidden"), false);
    assert_eq!(h.last()["persist"], json!({"setupDismissed": false}));
    assert_eq!(
        h.once("setup-go-mcp")[0]["focus"],
        true,
        "the first open step"
    );
    h.send(json!({"type": "ui.setupGo", "step": "origin"}));
    assert_eq!(h.once("origin-input")[0]["focus"], true);
    assert!(
        h.once("setup-go-mcp").is_empty(),
        "only the newest focus request is kept"
    );
    assert_eq!(
        state_writes(&h),
        0,
        "no setting and no stored state changed"
    );
    assert!(
        !h.fake.calls().iter().any(|call| matches!(
            call,
            Call::McpChanged | Call::UiMessage(_) | Call::HostRun(_)
        )),
        "and nothing else was asked of VS Code"
    );
    // A new webview restores the dismissal from its own state and starts in
    // the host language again.
    h.send(json!({"type": "ready", "state": {"setupDismissed": true, "other": 1}}));
    assert_eq!(h.last()["lang"], "ja");
    assert_eq!(h.field("setup-checklist", "hidden"), true);
    assert_eq!(h.field("setup-reopen", "hidden"), false);
    assert!(h.last().get("persist").is_none());
    assert_eq!(state_writes(&h), 0);
}

/// Replaces: 'browser preparation does not block disabling MCP or overwrite
/// newer panel settings'.
#[test]
fn a_definition_that_is_still_being_prepared_does_not_block_a_save() {
    let h = Harness::with(
        &[("enabled", json!(true))],
        Options {
            preparing: true,
            ..Options::default()
        },
    );
    h.open();
    assert_eq!(h.field("enabled", "checked"), true);
    assert!(
        h.context.state.with(|host| host.panel.refresh.running),
        "the definition is being resolved and waits for the runtime"
    );
    let started = Instant::now();
    h.send(json!({"type": "setEnabled", "enabled": false}));
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the save did not wait for the setup"
    );
    assert_eq!(h.writes(), [write("enabled", json!(false), WORKSPACE)]);
    assert_eq!(h.field("enabled", "checked"), false);
    assert_eq!(h.field("enabled", "disabled"), false);
    // Let the blocked computation end.
    h.context.stopping.cancel();
}

/// Replaces the host side of 'bulk client controls show detection and
/// per-client errors as text, and disabling stays available'
/// (`webview.test.cjs`): the buttons call the clients hooks, the busy state
/// ends, and the panel itself writes no setting for them.
#[test]
fn client_buttons_run_the_clients_hooks_and_end_their_busy_state() {
    let h = Harness::new(&[]);
    h.open();
    for kind in ["enableAllClients", "disableAllClients", "refreshClients"] {
        h.send(json!({"type": kind}));
        assert_eq!(h.field("clients-enable", "busy"), false, "{kind}");
        assert_eq!(h.field("clients-refresh", "disabled"), false, "{kind}");
        assert!(
            instruction(&h.last(), "clients-disable", "disabled").is_null(),
            "disabling is never locked"
        );
    }
    assert!(h.field("clients-list", "rows").is_array());
}

/// Replaces the host side of 'manual update button becomes usable again
/// after the host finishes a check' (`webview.test.cjs`) and the panel's
/// Open logs / Open Settings buttons.
#[test]
fn the_support_buttons_run_their_host_actions_and_a_check_shows_its_status() {
    let h = Harness::new(&[]);
    h.open();
    h.send(json!({"type": "openLogs"}));
    h.send(json!({"type": "openWorkspaceSettings"}));
    let actions: Vec<HostAction> = h
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::HostRun(action) => Some(action),
            _ => None,
        })
        .collect();
    assert_eq!(actions, [HostAction::ShowLog, HostAction::OpenSettings]);
    // Update checks are off in this window, so nothing touches the network.
    h.send(json!({"type": "checkForUpdates"}));
    assert_eq!(h.field("check-now", "disabled"), false);
    assert_eq!(h.text("update-status"), "更新確認は無効です。");
    assert_eq!(h.text("version"), env!("CARGO_PKG_VERSION"));
}

/// The hooks of this module: nothing is posted without a view, a change of
/// the host state is published, and a closed view gets nothing more.
#[test]
fn renders_are_posted_only_while_a_view_exists_and_follow_host_changes() {
    let h = Harness::new(&[]);
    refresh(&h.context);
    h.send(json!({"type": "ready", "state": null}));
    h.fake.user_sets("enabled", json!(true), WORKSPACE);
    h.settle();
    assert!(h.renders().is_empty(), "no view, no render");
    h.open();
    assert_eq!(h.field("enabled", "checked"), true);
    let before = h.renders().len();
    h.fake.user_sets("enabled", json!(false), WORKSPACE);
    h.settle();
    assert!(h.renders().len() > before, "a settings change is published");
    assert_eq!(h.field("enabled", "checked"), false);
    h.fake.set_trusted(false);
    h.settle();
    assert_eq!(h.field("enabled", "disabled"), true);
    assert_eq!(
        h.text("enabled-hint"),
        "Open a trusted workspace to change this."
    );
    // Every render is complete: it names the same elements whatever changed.
    let renders = h.renders();
    let ids = |render: &Value| -> Vec<Value> {
        render["ops"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|op| op.get("rev").is_none())
            .map(|op| op["id"].clone())
            .collect()
    };
    let last = renders.last().unwrap();
    for render in &renders[renders.len() - 3..] {
        assert_eq!(render["type"], "render");
        assert_eq!(ids(render), ids(last));
    }
    closed(&h.context);
    let before = h.renders().len();
    h.fake.set_trusted(true);
    h.send(json!({"type": "ui.language", "language": "ja"}));
    assert_eq!(h.renders().len(), before, "a closed view gets nothing");
    h.open();
    shutdown(&h.context);
    let before = h.renders().len();
    refresh(&h.context);
    h.settle();
    assert_eq!(h.renders().len(), before);
}

/// Replaces: 'editing origins does not require repairing an unused app
/// selection in All applications mode'. A stale or partial application pair
/// is not validated while every application is allowed, so it cannot block a
/// save of the origins.
#[test]
fn editing_origins_does_not_require_repairing_an_unused_app_selection_in_all_applications_mode() {
    for (id, path) in [
        ("Unused old selection", ""),
        ("", ""),
        ("", "/unused/old/selection"),
    ] {
        let h = Harness::new(&[
            ("enabled", json!(true)),
            ("allowAllApplications", json!(true)),
            ("desktopAppId", json!(id)),
            ("desktopAppPath", json!(path)),
        ]);
        h.open();
        h.send(json!({"type": "setBrowserOrigins", "origins": ["https://example.com"]}));
        assert_eq!(
            h.writes(),
            [write("browserOrigins", json!(["https://example.com"]), WORKSPACE)],
            "{id:?} {path:?}"
        );
        assert_eq!(h.setting("browserOrigins"), json!(["https://example.com"]));
        assert_eq!(h.text("origins-error"), "", "{id:?} {path:?}");
    }
}

/// The update status changes while no panel message is being handled (the
/// timer, or the command from the palette): every change is rendered.
#[test]
fn an_update_check_that_did_not_start_in_the_panel_renders_each_status_it_passes_through() {
    use crate::update_host::{
        self,
        support::{self, Script, VERSION},
    };
    let h = Harness::new(&[
        ("checkForUpdates", json!(true)),
        ("autoUpdate", json!(false)),
    ]);
    h.open();
    assert_eq!(
        h.text("update-status"),
        "GitHub を起動後と6時間ごとに確認します。"
    );
    let (platform, arch) = update_host::host();
    let archive = support::vsix(VERSION, platform, arch);
    let releases = support::releases(VERSION, &support::digest(&archive), None);
    updates::set_transport_for_test(&h.context, Script::serving(releases, archive));
    let before = h.renders().len();
    // As `command.run agentdesklink.checkForUpdates` does.
    let context = Arc::clone(&h.context);
    h.context.lanes.spawn(Lane::Updates, move || {
        let _ = updates::check(&context, true, &Cancel::new());
    });
    h.settle();
    let shown: Vec<String> = h.renders()[before..]
        .iter()
        .map(|render| {
            instruction(render, "update-status", "text")
                .as_str()
                .unwrap_or("")
                .to_owned()
        })
        .collect();
    let last = format!("v{VERSION} が利用可能です。自動更新は無効です。");
    assert_eq!(shown.last(), Some(&last), "{shown:?}");
    assert_eq!(h.field("check-now", "disabled"), false);
    // Turning the checks off withdraws the line at once.
    h.fake.user_sets("checkForUpdates", json!(false), WORKSPACE);
    h.settle();
    assert_eq!(h.text("update-status"), "更新確認は無効です。");
}

/// `panel.open` with the values the shim really sends: `webview.cspSource` of
/// VS Code is a list of sources with a quoted keyword, and the resources are
/// `asWebviewUri` addresses. (The VS Code test of the packaged extension
/// found that a made-up source hid a refusal of the real one.)
#[test]
fn the_panel_opens_with_the_csp_source_and_resource_addresses_of_a_real_vs_code() {
    let h = Harness::new(&[]);
    let source = "'self' https://*.vscode-cdn.net";
    let base = "https://file%2B.vscode-resource.vscode-cdn.net/c%3A/Users/someone/.vscode/extensions/agentdesklink.agentdesklink-0.1.12/media";
    let reply = open(
        &h.context,
        &json!({"cspSource": source, "resources": {
            "css": format!("{base}/settings.css"),
            "js": format!("{base}/settings.js"),
            "brand": format!("{base}/brand-mark.png"),
        }}),
        &Cancel::new(),
    )
    .expect("the real source list is accepted");
    let html = reply["html"].as_str().unwrap();
    assert!(html.contains(&format!("style-src {source}; script-src 'nonce-")), "{}", &html[..400]);
    assert!(html.contains(&format!("src=\"{base}/settings.js\"")));
    // What could change the policy is still refused, as a bad request.
    for bad in ["'self' https://x.test; script-src *", "'unsafe-inline'", ""] {
        let refused = open(
            &h.context,
            &json!({"cspSource": bad, "resources": {"css": "a", "js": "b", "brand": "c"}}),
            &Cancel::new(),
        );
        assert!(refused.is_err(), "{bad:?}");
    }
}
