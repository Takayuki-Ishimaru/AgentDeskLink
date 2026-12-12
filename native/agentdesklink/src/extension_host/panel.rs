//! P5. The settings panel (replaces `panel.ts`).
//!
//! Per-command save flows, the busy and error state, and the order of
//! writes (path first; when clearing, id first). `open`, `message` and
//! `closed` arrive on `Lane::Panel` in the order the shim sent them. Saves
//! and their confirmation modals run on `Lane::PanelSave` so that the panel
//! keeps answering while a modal is open. Rendering is `panel_render`;
//! the HTML comes from `adl_extension_core` (`panel_markup`).
//!
//! # What the webview sends
//!
//! `media/settings.js` forwards `{type, ...fields}` for a click, a change, a
//! key stroke in the origin field or Enter. The types are those of the old
//! panel plus the ones a script without logic needs:
//!
//! * `addBrowserOrigin` / `removeBrowserOrigin` (and the `Resource` pair)
//!   carry one origin; the new list is built here from the saved one. The old
//!   `setBrowserOrigins` / `setBrowserResourceOrigins` with a whole list are
//!   still accepted.
//! * `clearDesktopApp` is the Clear button (`setDesktopApp` with two empty
//!   strings, and the fields are emptied by a render instruction).
//! * `ui.language`, `ui.originInput`, `ui.setupDismiss`, `ui.setupReopen` and
//!   `ui.setupGo` only change what is shown. They never write a setting.
//! * `ready` carries the webview's saved state (`vscode.getState()`).
//!
//! # Publishing
//!
//! [`publish`] gathers the state and posts one complete render.
//! [`refresh`] also resolves the MCP definition again in the background and
//! publishes a second time when that is done (the old `postState`), so that
//! the status line and the effective permissions follow a change even when
//! VS Code has not asked for the definition.

use super::{
    approval, browser, clients, control,
    core::{self, Operation},
    desktop_app,
    host::{
        Cancel, ConfigTarget, Context, HostAction, HostChange, Lane, Level, OpenDialog, Revocation,
        UiItem, UiMessage,
    },
    panel_render::{OriginKind, Presenter},
    policy, provider,
    settings::{self, Key, Settings},
    updates,
    wire::RpcError,
};
use base64::Engine;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError, mpsc::channel},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Remaining minutes of standing grants are refreshed this often.
const GRANT_TICK: Duration = Duration::from_secs(30);

/// The period of the grant timer. Debug builds (the tests of the real
/// binary) may shorten it with `ADL_PANEL_GRANT_TICK_MS`; a release build
/// reads no such variable.
fn grant_tick() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("ADL_PANEL_GRANT_TICK_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms >= 10)
    {
        return Duration::from_millis(ms);
    }
    GRANT_TICK
}

const ALLOW_ALL: &str = "allow-all";
const ALLOW_ALL_TITLE: &str = "すべて許可 / Allow all";
const ALLOW_ALL_MESSAGE: &str =
    "すべての操作を確認なしで許可しますか？ / Allow all operations without per-action approval?";
// What allowAllOperations lifts: the per-control privacy and
// consequential-action checks, the form-submit and non-GET network gates, and
// the native control allowlist. Origin, loopback/private-network and app
// grants stay enforced.
const ALLOW_ALL_DETAIL: &str = "許可済みのサイトとアプリの範囲内で、AI は次の操作を 1 回ごとの確認なしで実行できるようになります。
• フォームの送信、ログイン、新規登録、注文・購入・支払い・送金の確定
• 削除・送信・解約・アップロードなど、取り消せない可能性のあるボタンのクリック
• パスワードや認証情報など秘密の可能性がある欄への入力
• サイトのスクリプトによるデータの送信・変更・削除（POST / PUT / DELETE）と、ファイルのダウンロード
• 座標指定のクリックと、設定したデスクトップアプリのすべてのコントロールの操作
引き続き有効: 許可した origin とアプリ、ループバック／プライベートネットワークの設定、保護領域、緊急停止。ローカルファイルを選んで送るアップロード操作は未対応です。
キャンセルすると、現在の権限段階のまま変更しません。

Within the sites and app you have granted, the AI will be able to do the following without asking each time:
• Submit forms, log in, sign up, and complete orders, purchases, payments and transfers
• Click buttons that may be irreversible: delete, send, cancel an account, upload
• Type into fields that may hold secrets, such as passwords and credentials
• Let page scripts send, change or delete data (POST / PUT / DELETE), and accept file downloads
• Click at coordinates, and operate every control of the configured desktop app
Still enforced: your granted origins and app, loopback / private-network settings, protected regions and the emergency stop. Choosing local files to upload is not supported.
Cancel keeps your current permission tier unchanged.";

const UNTRUSTED_SETTING: &str = "信頼できるフォルダーを開いてからワークスペース設定を保存できます / Open a trusted folder to save workspace settings.";
const UNTRUSTED_ORIGINS: &str =
    "信頼できるワークスペースでのみ保存できます。 / Open a trusted workspace to save origins.";
const UNTRUSTED_GRANTS: &str =
    "信頼できるワークスペースでのみ保存できます。 / Open a trusted workspace to save grants.";
const UNTRUSTED_RUNTIME: &str =
    "信頼できるワークスペースでのみ保存できます。 / Open a trusted workspace to save this setting.";
const UNTRUSTED_DESKTOP: &str = "信頼できるワークスペースでのみ保存できます。 / Open a trusted workspace to save the desktop app.";
const UNTRUSTED_BROWSE: &str =
    "信頼できるワークスペースでのみ選択できます。 / Open a trusted workspace to choose an app.";
const UNTRUSTED_TIER: &str =
    "信頼できるワークスペースでのみ変更できます。 / Open a trusted workspace to change this.";
const SAVED_RUNTIME_INVALID: &str = "保存済みの運用設定が無効です。値を修正してください。 / Saved runtime settings are invalid. Update the values to repair them.";
const INVALID_MINUTES: &str =
    "Enter a whole number of minutes from 1 to 60. / 1〜60 の整数分を入力してください。";
const IMAGES_UNAVAILABLE: &str = "ウィンドウ画像には対応するデスクトップヘルパーと有効なアプリ設定が必要です。 / Window images require a supported desktop helper and a valid configured app.";
const GRANT_UNAVAILABLE: &str = "Rust ランタイムではこの権限を有効にできません。 / This grant is unavailable in the Rust runtime.";
const GRANT_ENDED: &str = "この許可はすでに終了しています。 / That grant has already ended.";
const TOO_LARGE: &str = "permission settings exceed 65536 bytes";
/// The message of the old `ExtensionError('E_INVALID_ARGUMENT')`.
const INVALID_REQUEST: &str = "Invalid request.";
const INVALID_GRANTS: &str = "agentdesklink: invalid permission settings / 権限設定の形式が不正です。 All grants are denied until corrected. / 修正するまですべての権限を拒否します。";

/// Which error line of the panel a failure is shown in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ErrorLine {
    Enabled,
    Origins,
    Runtime,
    OperationMode,
    Global,
    Desktop,
    DesktopNotice,
}

impl ErrorLine {
    fn status_key(self) -> &'static str {
        match self {
            Self::Enabled => "enabledError",
            Self::Origins => "originsError",
            Self::Runtime => "runtimeError",
            Self::OperationMode => "operationModeError",
            Self::Global => "globalError",
            Self::Desktop => "desktopError",
            Self::DesktopNotice => "desktopNotice",
        }
    }
}

#[derive(Default)]
struct Refresh {
    running: bool,
    again: bool,
}

/// This module's part of `Host`: whether a view exists, busy and error state.
#[derive(Default)]
pub struct State {
    view: bool,
    busy: BTreeSet<&'static str>,
    errors: BTreeMap<ErrorLine, String>,
    presenter: Option<Presenter>,
    /// Held while one render is gathered and posted, so that an older state
    /// can never be posted after a newer one.
    publishing: Arc<Mutex<()>>,
    refresh: Refresh,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn with_panel<R>(context: &Context, action: impl FnOnce(&mut State, &mut Presenter) -> R) -> R {
    context.state.with(|host| {
        let panel = &mut host.panel;
        let mut presenter = panel.presenter.take().unwrap_or_else(|| {
            // One-shot numbers must differ from those of an earlier sidecar,
            // whose webview may still be open.
            Presenter::new(&context.init.language, now_ms().unsigned_abs() * 1_000)
        });
        let result = action(panel, &mut presenter);
        panel.presenter = Some(presenter);
        result
    })
}

fn set_busy(context: &Context, key: &'static str, busy: bool) {
    context.state.with(|host| {
        if busy {
            host.panel.busy.insert(key);
        } else {
            host.panel.busy.remove(key);
        }
    });
}

fn set_error(context: &Context, line: ErrorLine, text: Option<String>) {
    context.state.with(|host| match text {
        Some(text) => {
            host.panel.errors.insert(line, text);
        }
        None => {
            host.panel.errors.remove(&line);
        }
    });
}

fn workspace_ready(context: &Context) -> bool {
    context
        .state
        .with(|host| host.snapshot.trusted && !host.snapshot.folders.is_empty())
}

pub fn start(context: &Arc<Context>) {
    // The provider grants window images only for an application that passes
    // the same check as a typed pair in the panel.
    let platform = context.init.platform.clone();
    provider::set_desktop_validator(
        context,
        Arc::new(move |id, path| {
            desktop_app::validate(id, path, &platform)
                .ok()
                .map(|checked| (checked.app_id, checked.app_path))
        }),
    );
    // A standing grant was created, used or ended: the list and the summary
    // change, the MCP definition does not.
    let weak = Arc::downgrade(context);
    approval::on_grants_changed(context, move || {
        if let Some(context) = weak.upgrade() {
            let job = Arc::clone(&context);
            context.lanes.spawn(Lane::Panel, move || publish(&job));
        }
    });
    // Remaining minutes are rounded up and refreshed while a grant is
    // listed; a grant that ran out in between disappears with the refresh.
    let weak = Arc::downgrade(context);
    let stopping = context.stopping.clone();
    let _ = thread::Builder::new()
        .name("adl-panel-grants".into())
        .spawn(move || {
            let tick = grant_tick();
            while !stopping.wait(tick) {
                let Some(context) = weak.upgrade() else {
                    return;
                };
                let view = context.state.with(|host| host.panel.view);
                if view && !approval::grants(&context).is_empty() {
                    publish(&context);
                }
            }
        });
}

/// A CSP nonce: 16 unpredictable bytes in base64.
fn nonce() -> String {
    let mut hash = Sha256::new();
    hash.update(uuid::Uuid::new_v4().as_bytes());
    hash.update(uuid::Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::STANDARD.encode(&hash.finalize()[..16])
}

/// `panel.open` with `{cspSource, resources: {css, js, brand}}`; returns
/// `{"html": "..."}`. On `Lane::Panel`.
pub fn open(context: &Arc<Context>, params: &Value, _cancel: &Cancel) -> Result<Value, RpcError> {
    fn text(value: &Value) -> Result<&str, RpcError> {
        value.as_str().ok_or_else(RpcError::invalid_params)
    }
    let resources = &params["resources"];
    let markup = core::call(
        Operation::PanelMarkup,
        &json!({
            "language": context.init.language,
            "native": true,
            "platform": context.init.platform,
            "cspSource": text(&params["cspSource"])?,
            "nonce": nonce(),
            "stylesheet": text(&resources["css"])?,
            "script": text(&resources["js"])?,
            "brand": text(&resources["brand"])?,
            "localized": true,
        }),
    )
    .map_err(|_| RpcError::invalid_params())?;
    with_panel(context, |panel, presenter| {
        panel.view = true;
        presenter.set_localized(&markup["localized"]);
    });
    // The webview asks with `ready` once its script runs; this render is for
    // a view that is revealed again without reloading.
    refresh(context);
    Ok(json!({ "html": markup["html"] }))
}

/// The view was disposed. On `Lane::Panel`.
pub fn closed(context: &Arc<Context>) {
    context.state.with(|host| host.panel.view = false);
}

/// Asks for a fresh render (`VsCode::panel_post`) because state shown in the
/// panel changed. Callable from any thread; does nothing without a view.
pub fn refresh(context: &Arc<Context>) {
    let job = Arc::clone(context);
    context.lanes.spawn(Lane::Panel, move || post_state(&job));
}

/// Called last for every `host.changed`.
pub fn host_changed(context: &Arc<Context>, _change: &HostChange) {
    refresh(context);
}

pub fn shutdown(context: &Arc<Context>) {
    context.state.with(|host| host.panel.view = false);
}

// ---------------------------------------------------------------------------
// The state the panel shows
// ---------------------------------------------------------------------------

/// The registration state of the external AI clients as the panel shows it:
/// `{rows: [{name, detected, status, message}], busy, error}` (the old
/// `clientState` hook). The manager asks for a new render when it changes
/// (`clients::HostEnv::changed`). Before the manager exists there is nothing
/// to list.
fn client_state(context: &Context) -> Value {
    clients::state(context).map_or_else(
        || json!({ "rows": [], "busy": false, "error": "" }),
        |state| state.to_json(),
    )
}

/// Whether the tier was chosen explicitly at any scope
/// (`operationModeConfirmed`).
fn operation_mode_confirmed(context: &Context) -> bool {
    context.state.with(|host| {
        host.snapshot
            .config
            .get("operationMode")
            .is_some_and(|setting| {
                [&setting.folder, &setting.workspace, &setting.global]
                    .into_iter()
                    .any(|value| value.as_ref().is_some_and(|value| !value.is_null()))
            })
    })
}

/// The object the old host posted as `state`.
fn gather(context: &Arc<Context>) -> Value {
    let settings = settings::current(context);
    let runtime = settings::runtime_settings(&settings);
    // Saved values that cannot be used are reported until they are repaired
    // (the old panel kept the line until the next save after the repair).
    context.state.with(|host| {
        let errors = &mut host.panel.errors;
        if runtime.is_err() {
            errors
                .entry(ErrorLine::Runtime)
                .or_insert_with(|| SAVED_RUNTIME_INVALID.to_owned());
        } else if errors.get(&ErrorLine::Runtime).map(String::as_str) == Some(SAVED_RUNTIME_INVALID)
        {
            errors.remove(&ErrorLine::Runtime);
        }
    });
    let runtime = runtime.unwrap_or_default();
    let stopped = control::stopped(context);
    let (trusted, has_folder, busy, errors) = context.state.with(|host| {
        (
            host.snapshot.trusted,
            !host.snapshot.folders.is_empty(),
            host.panel.busy.clone(),
            host.panel.errors.clone(),
        )
    });
    let mut status = json!({
        "version": context.init.extension_version,
        "mcp": provider::mcp_status(context, stopped),
        "mcpError": provider::mcp_error(context),
        "update": updates::status(context),
    });
    for line in [
        ErrorLine::Enabled,
        ErrorLine::Origins,
        ErrorLine::Runtime,
        ErrorLine::OperationMode,
        ErrorLine::Desktop,
        ErrorLine::DesktopNotice,
        ErrorLine::Global,
    ] {
        status[line.status_key()] = json!(errors.get(&line).map_or("", String::as_str));
    }
    json!({
        "settings": {
            "enabled": settings.enabled(),
            "autoUpdate": settings.auto_update(),
            "checkForUpdates": settings.check_for_updates(),
            "browserOrigins": settings.raw(Key::BrowserOrigins),
            "allowAllBrowserOrigins": settings.raw(Key::AllowAllBrowserOrigins),
            "allowAllApplications": settings.raw(Key::AllowAllApplications),
            "browserResourceOrigins": settings.raw(Key::BrowserResourceOrigins),
            "allowLoopback": settings.raw(Key::AllowLoopback),
            "allowPrivateNetwork": settings.raw(Key::AllowPrivateNetwork),
            "allowPersonalData": settings.raw(Key::AllowPersonalData),
            "sessionIdleMinutes": runtime.session_ttl_ms / 60_000,
            "browserHeadless": runtime.browser_headless,
            // Normalised first: credentials or malformed URL components
            // never reach the webview.
            "browserProxyServer": runtime.browser_proxy_server,
            "browserProxyConnectByHostname": settings.flag(Key::BrowserProxyConnectByHostname),
            "desktopAppId": settings.raw(Key::DesktopAppId),
            "desktopAppPath": settings.raw(Key::DesktopAppPath),
            "allowPhysicalInput": settings.raw(Key::AllowPhysicalInput),
            "allowUnredactedImages": settings.raw(Key::AllowUnredactedImages),
            "operationMode": settings.raw(Key::OperationMode),
            "operationModeConfirmed": operation_mode_confirmed(context),
        },
        "platform": context.init.platform,
        "browser": browser::panel_view(context),
        "stopped": stopped,
        "trusted": trusted,
        "hasFolder": has_folder,
        "permissions": provider::panel_permissions(context, stopped),
        "grants": approval::grants(context).iter().map(approval::SiteGrant::to_json).collect::<Vec<_>>(),
        "clients": client_state(context),
        "busy": busy.iter().map(|key| ((*key).to_owned(), json!(true))).collect::<Map<String, Value>>(),
        "status": status,
    })
}

/// Posts one complete render of the current state (the old `publishState`).
/// Does nothing without a view. Never waits for the shim.
pub fn publish(context: &Arc<Context>) {
    let (view, gate) = context
        .state
        .with(|host| (host.panel.view, Arc::clone(&host.panel.publishing)));
    if !view {
        return;
    }
    let _gate = gate.lock().unwrap_or_else(PoisonError::into_inner);
    let state = gather(context);
    let render = with_panel(context, |panel, presenter| {
        panel.view.then(|| presenter.render(&state, now_ms()))
    });
    if let Some(render) = render {
        context.vscode.panel_post(&render);
    }
}

/// Publishes now, resolves the MCP definition again in the background and
/// publishes once more when that is done (the old `postState`).
fn post_state(context: &Arc<Context>) {
    if !context.state.with(|host| host.panel.view) {
        return;
    }
    publish(context);
    let begin = context.state.with(|host| {
        let refresh = &mut host.panel.refresh;
        if refresh.running {
            refresh.again = true;
            false
        } else {
            refresh.running = true;
            true
        }
    });
    if !begin {
        return;
    }
    let worker = Arc::clone(context);
    let spawned = thread::Builder::new()
        .name("adl-panel-mcp".into())
        .spawn(move || {
            loop {
                provider::definitions(&worker, &worker.stopping);
                publish(&worker);
                let again = worker.state.with(|host| {
                    let refresh = &mut host.panel.refresh;
                    refresh.running = std::mem::take(&mut refresh.again);
                    refresh.running
                });
                if !again || worker.stopping.is_cancelled() {
                    worker.state.with(|host| host.panel.refresh.running = false);
                    return;
                }
            }
        });
    if spawned.is_err() {
        context
            .state
            .with(|host| host.panel.refresh.running = false);
    }
}

// ---------------------------------------------------------------------------
// Messages from the webview
// ---------------------------------------------------------------------------

/// The typed facts of a message that the command rules need: free-form
/// strings and numbers stay here for the validators and actions that use
/// them (`decodePanelCommand`).
fn digest(message: &Map<String, Value>) -> Value {
    let short = |key: &str, max: usize| {
        message
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| text.encode_utf16().count() <= max)
    };
    let is_string = |key: &str| message.get(key).is_some_and(Value::is_string);
    json!({
        "type": short("type", 40),
        "enabled": message.get("enabled").and_then(Value::as_bool),
        "origins": message
            .get("origins")
            .and_then(Value::as_array)
            .is_some_and(|origins| origins.iter().all(Value::is_string)),
        "appId": is_string("appId"),
        "appPath": is_string("appPath"),
        "browserId": is_string("id"),
        "grantId": short("id", 36),
        "minutes": message.get("minutes").is_some_and(Value::is_number),
        "proxy": is_string("proxy"),
        "mode": short("mode", 9),
        "origin": is_string("origin"),
        "language": short("language", 2),
        "step": short("step", 6),
    })
}

fn queue(context: &Arc<Context>, lane: Lane, job: impl FnOnce(&Arc<Context>) + Send + 'static) {
    let worker = Arc::clone(context);
    context.lanes.spawn(lane, move || job(&worker));
}

/// Runs `job` on another lane and waits for it.
fn on_lane(
    context: &Arc<Context>,
    lane: Lane,
    job: impl FnOnce(&Arc<Context>) -> Result<(), RpcError> + Send + 'static,
) -> Result<(), RpcError> {
    let (done, wait) = channel();
    queue(context, lane, move |context| {
        let _ = done.send(job(context));
    });
    wait.recv().unwrap_or_else(|_| Err(RpcError::internal()))
}

/// The saved list of one of the two origin settings, as strings.
fn saved_origins(context: &Context, key: Key) -> Vec<Value> {
    settings::current(context)
        .raw(key)
        .as_array()
        .into_iter()
        .flatten()
        .filter(|origin| origin.is_string())
        .cloned()
        .collect()
}

/// The settings a panel command can name.
fn saved_key(name: &str) -> Option<Key> {
    Some(match name {
        "enabled" => Key::Enabled,
        "autoUpdate" => Key::AutoUpdate,
        "checkForUpdates" => Key::CheckForUpdates,
        "allowAllBrowserOrigins" => Key::AllowAllBrowserOrigins,
        "allowAllApplications" => Key::AllowAllApplications,
        "allowLoopback" => Key::AllowLoopback,
        "allowPrivateNetwork" => Key::AllowPrivateNetwork,
        "allowPersonalData" => Key::AllowPersonalData,
        "allowPhysicalInput" => Key::AllowPhysicalInput,
        "allowUnredactedImages" => Key::AllowUnredactedImages,
        "sessionIdleMinutes" => Key::SessionIdleMinutes,
        "browserHeadless" => Key::BrowserHeadless,
        "browserProxyServer" => Key::BrowserProxyServer,
        "browserProxyConnectByHostname" => Key::BrowserProxyConnectByHostname,
        _ => return None,
    })
}

/// One message from the webview (at most 256 KiB). On `Lane::Panel`.
pub fn message(context: &Arc<Context>, message: Value) {
    let Value::Object(fields) = message else {
        return;
    };
    let Ok(command) = core::call(Operation::PanelCommand, &digest(&fields)) else {
        return;
    };
    let Some(action) = command["action"].as_str() else {
        return;
    };
    let text = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let enabled = fields
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let key = command["key"].as_str().and_then(saved_key);
    match action {
        "workspaceToggle" | "globalToggle" => {
            let Some(key) = key else { return };
            let (target, line) = if action == "workspaceToggle" {
                (ConfigTarget::Workspace, ErrorLine::Enabled)
            } else {
                (ConfigTarget::Global, ErrorLine::Global)
            };
            queue(context, Lane::PanelSave, move |context| {
                save_toggle(context, key, enabled, target, line);
            });
        }
        "saveOrigins" => {
            let origins = fields.get("origins").cloned().unwrap_or_default();
            queue(context, Lane::PanelSave, move |context| {
                save_origins(context, origins);
            });
        }
        "saveResourceOrigins" => {
            let origins = fields.get("origins").cloned().unwrap_or_default();
            queue(context, Lane::PanelSave, move |context| {
                save_grant(
                    context,
                    Key::BrowserResourceOrigins,
                    origins,
                    ErrorLine::Origins,
                );
            });
        }
        "addOrigin" | "addResourceOrigin" | "removeOrigin" | "removeResourceOrigin" => {
            let resource = action.ends_with("ResourceOrigin");
            let add = action.starts_with("add");
            let origin = text("origin");
            let origin = if add {
                origin.trim().to_owned()
            } else {
                origin
            };
            if add && origin.is_empty() {
                return;
            }
            queue(context, Lane::PanelSave, move |context| {
                let (key, kind) = if resource {
                    (Key::BrowserResourceOrigins, OriginKind::Resource)
                } else {
                    (Key::BrowserOrigins, OriginKind::Navigation)
                };
                if add {
                    // Busy in the same step as the note of what was typed: a
                    // render from another thread in between would otherwise
                    // take the save for finished and keep the input.
                    with_panel(context, |panel, presenter| {
                        panel.busy.insert("origins");
                        presenter.adding(kind, &origin);
                    });
                }
                // The list at the time of the save, so that two quick
                // removals do not undo each other.
                let mut origins = saved_origins(context, key);
                if add {
                    origins.push(json!(origin));
                } else if let Some(index) = origins.iter().position(|saved| *saved == origin) {
                    origins.remove(index);
                }
                if resource {
                    save_grant(context, key, Value::Array(origins), ErrorLine::Origins);
                } else {
                    save_origins(context, Value::Array(origins));
                }
            });
        }
        "grantToggle" | "desktopToggle" => {
            let Some(key) = key else { return };
            let line = if action == "desktopToggle" {
                ErrorLine::Desktop
            } else {
                ErrorLine::Origins
            };
            queue(context, Lane::PanelSave, move |context| {
                save_grant(context, key, json!(enabled), line);
            });
        }
        "saveDesktopApp" | "clearDesktopApp" => {
            let clear = action == "clearDesktopApp";
            let (app_id, app_path) = if clear {
                (String::new(), String::new())
            } else {
                (text("appId"), text("appPath"))
            };
            with_panel(context, |_, presenter| {
                if clear {
                    presenter.desktop_clearing();
                } else {
                    presenter.desktop_saving();
                }
            });
            // The fields are emptied at once, before the save is done.
            publish(context);
            queue(context, Lane::PanelSave, move |context| {
                save_desktop_app(context, &app_id, &app_path);
            });
        }
        // Browse only fills the fields; the dialog is a modal like a save's.
        "browseDesktopApp" => queue(context, Lane::PanelSave, browse_desktop_app),
        "retryBrowserSetup" => queue(context, Lane::Misc, |context| {
            run_guarded(context, "browser", |context| {
                provider::retry_setup(context);
                Ok(())
            });
        }),
        "useInstalledBrowser" => {
            let id = text("id");
            queue(context, Lane::Misc, move |context| {
                run_guarded(context, "browser", |context| {
                    browser::use_installed(context, &id)
                });
            });
        }
        "clearInstalledBrowser" => queue(context, Lane::Misc, |context| {
            run_guarded(context, "browser", browser::clear_choice);
        }),
        "saveRuntime" => {
            let Some(key) = key else { return };
            let value = command["field"]
                .as_str()
                .and_then(|field| fields.get(field))
                .cloned()
                .unwrap_or_default();
            queue(context, Lane::PanelSave, move |context| {
                save_runtime(context, key, value);
            });
        }
        "saveOperationMode" => {
            let mode = command["mode"].as_str().unwrap_or("").to_owned();
            queue(context, Lane::PanelSave, move |context| {
                save_operation_mode(context, &mode);
            });
        }
        "revokeSiteGrant" => {
            let id = text("id");
            run_guarded(context, "grants", |context| {
                if approval::revoke_grant(context, &id) {
                    Ok(())
                } else {
                    Err(RpcError::failed(GRANT_ENDED))
                }
            });
        }
        // Stop and resume bypass the save queue and the trust checks, and
        // never wait behind a modal.
        "emergencyStop" => queue(context, Lane::Control, |context| {
            run_guarded(context, "stop", |context| {
                control::emergency_stop(context, &context.stopping)
            });
        }),
        "resumeOperations" => queue(context, Lane::Control, |context| {
            run_guarded(context, "resume", |context| {
                control::resume(context, &context.stopping)
            });
        }),
        "saveClients" => {
            if command["enabled"] == true {
                // Enabling waits for the saves before it; the work itself
                // runs on the clients lane.
                queue(context, Lane::PanelSave, |context| {
                    run_guarded(context, "clients", |context| {
                        on_lane(context, Lane::Clients, |context| {
                            clients::set_all_enabled(context, true, &context.stopping)
                        })
                    });
                });
            } else {
                // Disabling stays available while something else is saving.
                queue(context, Lane::Clients, |context| {
                    run_guarded(context, "clients", |context| {
                        clients::set_all_enabled(context, false, &context.stopping)
                    });
                });
            }
        }
        "refreshClients" => queue(context, Lane::Clients, |context| {
            run_guarded(context, "clients", |context| {
                clients::refresh(context, &context.stopping)
            });
        }),
        "checkForUpdates" => queue(context, Lane::Updates, |context| {
            set_busy(context, "checkNow", true);
            post_state(context);
            // Failures are reported through the status line and the log.
            let _ = updates::check(context, true, &context.stopping);
            set_busy(context, "checkNow", false);
            post_state(context);
        }),
        "openLogs" => queue(context, Lane::Misc, |context| {
            let _ = context.vscode.host_run(&HostAction::ShowLog);
        }),
        "openWorkspaceSettings" => queue(context, Lane::Misc, |context| {
            let _ = context.vscode.host_run(&HostAction::OpenSettings);
        }),
        "ready" => {
            let saved = fields.get("state").cloned().unwrap_or_default();
            with_panel(context, |_, presenter| presenter.ready(&saved));
            post_state(context);
        }
        // Presentation only: nothing is written and nothing is resolved.
        "uiLanguage" => {
            let language = command["language"].as_str().unwrap_or("en").to_owned();
            with_panel(context, |_, presenter| presenter.set_language(&language));
            publish(context);
        }
        "uiOriginInput" => {
            let typed = text("origin");
            with_panel(context, |_, presenter| presenter.origin_input(&typed));
            publish(context);
        }
        "uiSetupDismiss" => {
            with_panel(context, |_, presenter| presenter.setup_dismiss());
            publish(context);
        }
        "uiSetupReopen" => {
            with_panel(context, |_, presenter| presenter.setup_reopen());
            publish(context);
        }
        "uiSetupGo" => {
            let step = command["step"].as_str().unwrap_or("").to_owned();
            with_panel(context, |_, presenter| presenter.setup_go(&step));
            publish(context);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Save flows (on `Lane::PanelSave`, one at a time)
// ---------------------------------------------------------------------------

fn update(
    context: &Context,
    key: Key,
    value: &Value,
    target: ConfigTarget,
) -> Result<(), RpcError> {
    context
        .vscode
        .config_update(settings::key_name(key), value, target)
}

/// Why a save did not happen: the description of the rule that was broken
/// (or of invalid grants in general) and the detail. The error line shows
/// `<description> / Failed to save <what>: <detail>`.
type Refused = (String, String);

/// The grants with one setting replaced, validated the way the server will
/// read them.
fn candidate(
    settings: &Settings,
    changes: &[(Key, Value)],
) -> Result<settings::Permissions, Refused> {
    let mut input = settings.grant_input();
    for (key, value) in changes {
        input[settings::key_name(*key)] = value.clone();
    }
    let grants = settings::normalize_permissions(&input)
        .map_err(|error| (error.describe(), INVALID_REQUEST.to_owned()))?;
    if grants.to_env_json().len() > settings::MAX_GRANT_BYTES {
        return Err((INVALID_GRANTS.to_owned(), TOO_LARGE.to_owned()));
    }
    Ok(grants)
}

/// `enabled` (workspace), `autoUpdate` and `checkForUpdates` (user).
fn save_toggle(
    context: &Arc<Context>,
    key: Key,
    value: bool,
    target: ConfigTarget,
    line: ErrorLine,
) {
    set_error(context, line, None);
    if target == ConfigTarget::Workspace && !workspace_ready(context) {
        set_error(context, line, Some(UNTRUSTED_SETTING.to_owned()));
        post_state(context);
        return;
    }
    let busy = match key {
        Key::Enabled => "enabled",
        Key::AutoUpdate => "auto",
        _ => "check",
    };
    set_busy(context, busy, true);
    post_state(context);
    if let Err(error) = update(context, key, &json!(value), target) {
        let name = settings::key_name(key);
        let text = format!(
            "設定の保存に失敗しました / Failed to save setting ({name}): {}",
            error.message
        );
        set_error(context, line, Some(text.clone()));
        context.toast(Level::Error, text);
        context
            .log
            .error(format!("save failed {name}: {}", error.message));
    }
    set_busy(context, busy, false);
    post_state(context);
}

fn save_origins(context: &Arc<Context>, origins: Value) {
    let line = ErrorLine::Origins;
    set_error(context, line, None);
    if !workspace_ready(context) {
        set_error(context, line, Some(UNTRUSTED_ORIGINS.to_owned()));
        set_busy(context, "origins", false);
        post_state(context);
        return;
    }
    let result = candidate(
        &settings::current(context),
        &[(Key::BrowserOrigins, origins)],
    )
    .and_then(|grants| {
        set_busy(context, "origins", true);
        post_state(context);
        update(
            context,
            Key::BrowserOrigins,
            &json!(grants.browser_origins),
            ConfigTarget::Workspace,
        )
        .map_err(|error| (INVALID_GRANTS.to_owned(), error.message))
    });
    if let Err((described, message)) = result {
        set_error(
            context,
            line,
            Some(format!(
                "{described} / Failed to save browser origins: {message}"
            )),
        );
        context
            .log
            .error(format!("save failed browserOrigins: {message}"));
    }
    set_busy(context, "origins", false);
    post_state(context);
}

/// The boolean grants and the resource origins.
fn save_grant(context: &Arc<Context>, key: Key, value: Value, line: ErrorLine) {
    set_error(context, line, None);
    let busy = if line == ErrorLine::Desktop {
        "desktop"
    } else {
        "origins"
    };
    if !workspace_ready(context) {
        set_error(context, line, Some(UNTRUSTED_GRANTS.to_owned()));
        set_busy(context, busy, false);
        post_state(context);
        return;
    }
    let name = settings::key_name(key);
    let result =
        candidate(&settings::current(context), &[(key, value.clone())]).and_then(|grants| {
            set_busy(context, busy, true);
            post_state(context);
            if value == true {
                let verified = key == Key::AllowUnredactedImages
                    && provider::can_enable_window_images(context, &grants);
                let permitted = core::call(
                    Operation::PanelPermission,
                    &json!({
                        "kind": "grant",
                        "native": true,
                        "key": name,
                        "verifiedImages": verified,
                    }),
                );
                if permitted != Ok(json!(true)) {
                    let reason = if key == Key::AllowUnredactedImages {
                        IMAGES_UNAVAILABLE
                    } else {
                        GRANT_UNAVAILABLE
                    };
                    return Err((INVALID_GRANTS.to_owned(), reason.to_owned()));
                }
            }
            let persisted = if key == Key::BrowserResourceOrigins {
                json!(grants.browser_resource_origins)
            } else {
                value.clone()
            };
            update(context, key, &persisted, ConfigTarget::Workspace)
                .map_err(|error| (INVALID_GRANTS.to_owned(), error.message))
        });
    if let Err((described, message)) = result {
        set_error(
            context,
            line,
            Some(format!("{described} / Failed to save {name}: {message}")),
        );
        context.log.error(format!("save failed {name}: {message}"));
    }
    set_busy(context, busy, false);
    post_state(context);
}

/// `Number.isSafeInteger` and the range of the idle timeout.
fn whole_minutes(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && (1.0..=60.0).contains(&number)).then_some(number as i64)
}

fn save_runtime(context: &Arc<Context>, key: Key, value: Value) {
    let line = ErrorLine::Runtime;
    set_error(context, line, None);
    if !workspace_ready(context) {
        set_error(context, line, Some(UNTRUSTED_RUNTIME.to_owned()));
        post_state(context);
        return;
    }
    let settings = settings::current(context);
    let next = |wanted: Key| {
        if wanted == key {
            &value
        } else {
            settings.raw(wanted)
        }
    };
    let checked = (|| {
        if value.is_number() && whole_minutes(&value).is_none() {
            return Err(INVALID_MINUTES.to_owned());
        }
        let minutes = Some(next(Key::SessionIdleMinutes))
            .filter(|minutes| minutes.is_number())
            .and_then(whole_minutes)
            .ok_or_else(|| INVALID_REQUEST.to_owned())?;
        let mut input = json!({
            "sessionTtlMs": minutes * 60_000,
            "browserHeadless": next(Key::BrowserHeadless),
            "browserProxyServer": next(Key::BrowserProxyServer),
        });
        // Sent only when on, as in the definition's environment.
        if *next(Key::BrowserProxyConnectByHostname) == true {
            input["browserProxyConnectByHostname"] = json!(true);
        }
        let runtime =
            settings::normalize_runtime_settings(&input).map_err(|_| INVALID_REQUEST.to_owned())?;
        Ok(match key {
            Key::SessionIdleMinutes => json!(minutes),
            Key::BrowserHeadless => json!(runtime.browser_headless),
            Key::BrowserProxyServer => json!(runtime.browser_proxy_server),
            _ => next(Key::BrowserProxyConnectByHostname).clone(),
        })
    })();
    let result = checked.and_then(|persisted| {
        set_busy(context, "runtime", true);
        post_state(context);
        update(context, key, &persisted, ConfigTarget::Workspace).map_err(|error| error.message)
    });
    if let Err(message) = result {
        set_error(
            context,
            line,
            Some(format!(
                "設定値が無効です。 / Invalid runtime setting: {message}"
            )),
        );
        context
            .log
            .error(format!("save failed runtime settings: {message}"));
    }
    set_busy(context, "runtime", false);
    post_state(context);
}

/// A trusted per-workspace pair: the id never exists without a path (the
/// path is written first when setting, last when clearing).
fn save_desktop_app(context: &Arc<Context>, app_id: &str, app_path: &str) {
    set_error(context, ErrorLine::Desktop, None);
    set_error(context, ErrorLine::DesktopNotice, None);
    if !workspace_ready(context) {
        set_error(
            context,
            ErrorLine::Desktop,
            Some(UNTRUSTED_DESKTOP.to_owned()),
        );
        post_state(context);
        return;
    }
    let checked = match desktop_app::validate(app_id, app_path, &context.init.platform) {
        Ok(checked) => checked,
        Err(message) => {
            set_error(context, ErrorLine::Desktop, Some(message));
            post_state(context);
            return;
        }
    };
    let result = candidate(
        &settings::current(context),
        &[
            (Key::DesktopAppId, json!(checked.app_id)),
            (Key::DesktopAppPath, json!(checked.app_path)),
        ],
    )
    .and_then(|grants| {
        set_busy(context, "desktop", true);
        post_state(context);
        let clear = grants.desktop_app_id.is_empty();
        let order = core::call(
            Operation::PanelDesktopWriteOrder,
            &json!({ "clear": clear }),
        )
        .map_err(|_| (INVALID_GRANTS.to_owned(), INVALID_REQUEST.to_owned()))?;
        for name in order.as_array().into_iter().flatten() {
            let (key, saved) = match name.as_str() {
                Some("desktopAppId") => (Key::DesktopAppId, &grants.desktop_app_id),
                Some("desktopAppPath") => (Key::DesktopAppPath, &grants.desktop_app_path),
                _ => continue,
            };
            let value = if clear { json!("") } else { json!(saved) };
            update(context, key, &value, ConfigTarget::Workspace)
                .map_err(|error| (INVALID_GRANTS.to_owned(), error.message))?;
        }
        Ok(())
    });
    match result {
        Ok(()) => set_error(
            context,
            ErrorLine::DesktopNotice,
            Some(checked.notes.join(" ")).filter(|notes| !notes.is_empty()),
        ),
        Err((described, message)) => {
            set_error(
                context,
                ErrorLine::Desktop,
                Some(format!(
                    "{described} / Failed to save the desktop app: {message}"
                )),
            );
            context
                .log
                .error(format!("save failed desktop app: {message}"));
        }
    }
    set_busy(context, "desktop", false);
    post_state(context);
}

/// Browse only fills the fields of the webview; nothing is saved until the
/// user presses Save.
fn browse_desktop_app(context: &Arc<Context>) {
    set_error(context, ErrorLine::Desktop, None);
    set_error(context, ErrorLine::DesktopNotice, None);
    if !workspace_ready(context) {
        set_error(
            context,
            ErrorLine::Desktop,
            Some(UNTRUSTED_BROWSE.to_owned()),
        );
        post_state(context);
        return;
    }
    let platform = context.init.platform.as_str();
    let default_path = match platform {
        "darwin" => "/Applications".to_owned(),
        "win32" => std::env::var("ProgramFiles").unwrap_or_else(|_| "C:\\Program Files".into()),
        _ => "/usr/bin".to_owned(),
    };
    let dialog = OpenDialog {
        title: "デスクトップアプリを選択 / Choose the desktop app".into(),
        open_label: "選択 / Select".into(),
        default_path: Some(default_path),
        files: true,
        folders: platform == "darwin",
        filters: if platform == "win32" {
            BTreeMap::from([("Applications (*.exe)".to_owned(), vec!["exe".to_owned()])])
        } else {
            BTreeMap::new()
        },
    };
    let Ok(Some(selected)) = context.vscode.ui_open_dialog(&dialog, &context.stopping) else {
        return;
    };
    match desktop_app::resolve_selection(&selected, platform) {
        Ok(pick) => with_panel(context, |_, presenter| {
            presenter.picked(
                &pick.app_path,
                pick.app_id.as_deref(),
                pick.replace_id,
                &pick.notes,
            );
        }),
        Err(message) => set_error(context, ErrorLine::Desktop, Some(message)),
    }
    post_state(context);
}

fn save_operation_mode(context: &Arc<Context>, mode: &str) {
    let line = ErrorLine::OperationMode;
    set_error(context, line, None);
    if !workspace_ready(context) {
        set_error(context, line, Some(UNTRUSTED_TIER.to_owned()));
        post_state(context);
        return;
    }
    set_busy(context, "operationMode", true);
    post_state(context);
    if let Err(error) = set_operation_mode(context, mode) {
        set_error(
            context,
            line,
            Some(format!(
                "権限段階を変更できませんでした。 / Could not change permission tier: {}",
                error.message
            )),
        );
        context
            .log
            .error(format!("operation mode change failed: {}", error.message));
    }
    set_busy(context, "operationMode", false);
    post_state(context);
}

/// Applies a permission tier (the old `setOperationMode` hook). Switching to
/// "all operations" needs the user's confirmation in a modal; cancelling
/// leaves every setting as it was.
fn set_operation_mode(context: &Arc<Context>, mode: &str) -> Result<(), RpcError> {
    if !workspace_ready(context) {
        return Err(RpcError::failed(
            "信頼できるワークスペースが必要です / A trusted workspace is required.",
        ));
    }
    let plan = core::call(
        Operation::PanelPermission,
        &json!({ "kind": "tier", "native": true, "mode": mode }),
    )
    .map_err(|_| RpcError::invalid_params())?;
    if plan["confirmAll"] == true {
        let confirmed = context.vscode.ui_message(
            &UiMessage {
                level: Level::Warning,
                text: ALLOW_ALL_MESSAGE.into(),
                modal: true,
                detail: Some(ALLOW_ALL_DETAIL.into()),
                items: vec![UiItem {
                    id: ALLOW_ALL.into(),
                    title: ALLOW_ALL_TITLE.into(),
                    close: false,
                }],
            },
            &context.stopping,
        )?;
        if confirmed.as_deref() != Some(ALLOW_ALL) {
            return Ok(());
        }
    }
    // External AI clients are held while the settings are rewritten, and
    // what was handed out under the old tier is withdrawn first.
    let hold = control::pause_external(context);
    policy::revoke(context, Revocation::Config);
    let applied = (|| {
        for write in plan["writes"].as_array().into_iter().flatten() {
            let key = write["key"].as_str().ok_or_else(RpcError::internal)?;
            context
                .vscode
                .config_update(key, &write["value"], ConfigTarget::Workspace)?;
        }
        Ok(())
    })();
    let resumed =
        applied.is_ok() && hold.is_some_and(|hold| control::resume_external(context, &hold.epoch));
    provider::invalidate(context);
    if resumed && settings::current(context).sync_clients() {
        // The registrations were revoked with the old tier; this window
        // registers them again with the new one (`clients.sync(true, true)`).
        let _ = on_lane(context, Lane::Clients, |context| {
            clients::register_again(context, &context.stopping)
        });
    }
    applied
}

/// Runs an action that has no save queue and no trust check; a failure is
/// shown in the panel and as a notification.
fn run_guarded(
    context: &Arc<Context>,
    busy: &'static str,
    action: impl FnOnce(&Arc<Context>) -> Result<(), RpcError>,
) {
    set_error(context, ErrorLine::Global, None);
    set_busy(context, busy, true);
    post_state(context);
    if let Err(error) = action(context) {
        let text = format!("操作に失敗しました / Operation failed: {}", error.message);
        set_error(context, ErrorLine::Global, Some(text.clone()));
        context.toast(Level::Error, text);
        context
            .log
            .error(format!("{busy} failed: {}", error.message));
    }
    set_busy(context, busy, false);
    post_state(context);
}

#[cfg(test)]
mod tests;
