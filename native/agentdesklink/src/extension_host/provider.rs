//! P3. MCP server definitions (replaces `McpProvider` of `extension.ts`).
//!
//! Owns the generation counter, the launch fingerprint and the readiness
//! rules (`adl_extension_core` operations 2, 3 and 5). Guarantees to keep:
//! no definition while disabled, untrusted or without a folder (and then the
//! runtime is not touched); concurrent calls join one computation;
//! credentials are published only after the approval listener holds the new
//! token; a result carries the `seq` it was computed for, and the shim
//! discards it when its own `seq` has moved on.
//!
//! # How a definition stays current
//!
//! Every revocation ([`invalidate`]) increases the generation. A computation
//! remembers the generation, the folders and the operation epoch it started
//! with and checks them again after every step that can take time
//! (`launch::current`); if anything moved it publishes nothing. The answer to
//! `mcp.provide` names the `seq` of the snapshot that was current at the last
//! check, and every `host.changed` is followed by `mcp.changed`, so an answer
//! the shim discards is always asked for again.
//!
//! # Seams for the packages that are built in parallel
//!
//! * The approval broker (`approval`) hands out the credentials
//!   (`approval::credentials`, once the context is current for the epoch).
//!   Without credentials no approval endpoint is published and the server
//!   refuses what would need an approval. `policy::start` registers the gate
//!   that tells the broker what a request may name. `Status::approval_available`
//!   is the old `nativeApprovalAvailable`.
//! * The desktop application check (P5) is [`set_desktop_validator`]. Without
//!   it an explicitly configured application is never given window images.

use super::{
    approval, browser, control,
    core::{self, Operation},
    host::{self, Cancel, Context, HostChange},
    policy, runtime,
    settings::{self, Key, Permissions},
    wire::RpcError,
};
use adl_extension_core::{launch_current, launch_fingerprint, launch_readiness};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

/// What the panel says while a definition is published.
pub const NATIVE_STATUS: &str = "Rust ランタイムは、権限設定で許可した HTTP(S) サイトをインストール済みの Chromium で開き、選択した権限段階に従って操作します。 / The Rust runtime opens the HTTP(S) sites your permission settings allow in installed Chromium and acts within the selected permission tier.";

/// "All applications" names no single application to verify: the helper
/// captures whichever granted window is opened.
const ALL_APPLICATIONS: (&str, &str) = ("*", "");

/// Validates a configured desktop application `(id, path)` and returns the
/// pair as it would be saved, or `None` when it is not usable.
pub type DesktopValidator = Arc<dyn Fn(&str, &str) -> Option<(String, String)> + Send + Sync>;

/// One MCP server definition as the shim receives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Definition {
    pub label: String,
    /// The bundled executable (this process's own file).
    pub command: String,
    pub args: Vec<String>,
    /// `None` removes a variable the server could otherwise inherit.
    pub env: BTreeMap<String, Option<String>>,
    /// `<extension version>+<fingerprint>`; VS Code restarts the server when
    /// it changes.
    pub version: String,
    /// The URI of the workspace folder the server runs in.
    pub cwd_folder: String,
}

impl Definition {
    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "command": self.command,
            "args": self.args,
            "env": self.env,
            "version": self.version,
            "cwdFolder": self.cwd_folder,
        })
    }

    /// The variables that are set, for a launch outside VS Code (`getLaunch`).
    #[cfg(test)]
    pub fn launch_env(&self) -> BTreeMap<String, String> {
        self.env
            .iter()
            .filter_map(|(key, value)| Some((key.clone(), value.clone()?)))
            .collect()
    }
}

/// The outcome of one computation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Computed {
    /// The `seq` of the snapshot the definitions are valid for.
    pub seq: u64,
    pub definitions: Vec<Definition>,
    /// The caller's `Cancel` ended the computation.
    cancelled: bool,
}

struct Flight {
    generation: u64,
    result: Mutex<Option<Computed>>,
    done: Condvar,
}

/// This module's part of `Host`.
#[derive(Default)]
pub struct State {
    /// `start` has run. Before that nothing can have been published, so
    /// there is nothing to tell VS Code about.
    started: bool,
    generation: u64,
    disposed: bool,
    last_error: Option<String>,
    helper: Option<PathBuf>,
    image_target: Option<(String, String)>,
    native_runtime: bool,
    approval_available: bool,
    pending_setups: u32,
    flight: Option<Arc<Flight>>,
    desktop_validator: Option<DesktopValidator>,
}

/// What the panel and the approval broker need to know about the published
/// definition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Why nothing is published, when the reason is worth showing.
    pub last_error: Option<String>,
    /// The verified desktop helper of the published definition.
    pub helper: Option<PathBuf>,
    /// A definition is published (`nativeRuntime`).
    pub native_runtime: bool,
    /// The published definition carries approval credentials.
    pub approval_available: bool,
    /// A computation is waiting for the runtime or the browser.
    pub preparing: bool,
    /// The desktop application the published definition may capture.
    pub image_target: Option<(String, String)>,
}

pub fn status(context: &Context) -> Status {
    context.state.with(|host| Status {
        last_error: host.provider.last_error.clone(),
        helper: host.provider.helper.clone(),
        native_runtime: host.provider.native_runtime,
        approval_available: host.provider.approval_available,
        preparing: host.provider.pending_setups > 0,
        image_target: host.provider.image_target.clone(),
    })
}

/// The verified desktop helper of the published definition, for a caller
/// that holds the state lock (`policy::approval_facts`).
pub fn helper_of(host: &host::Host) -> Option<&PathBuf> {
    host.provider.helper.as_ref()
}

/// See the module documentation. Called by `panel::start`.
pub fn set_desktop_validator(context: &Context, validator: DesktopValidator) {
    context
        .state
        .with(|host| host.provider.desktop_validator = Some(validator));
}

pub fn start(context: &Arc<Context>) {
    context.state.with(|host| host.provider.started = true);
}

/// Advances the generation. Returns whether VS Code has to be told.
fn bump(context: &Context) -> bool {
    context.state.with(|host| {
        let provider = &mut host.provider;
        if !provider.disposed {
            provider.generation += 1;
            provider.last_error = None;
            provider.helper = None;
            provider.image_target = None;
            provider.native_runtime = false;
            provider.approval_available = false;
        }
        provider.started
    })
}

/// Withdraws the published definitions and tells VS Code to ask again.
/// Callable from any thread, hooks and the state lock included.
///
/// The withdrawal is complete when this returns, except when the caller
/// holds the state lock: the generation then changes as soon as the lock is
/// free. A computation that slips through in between publishes credentials
/// the caller has already revoked, which the server cannot use, and is asked
/// for again by the notification below.
pub fn invalidate(context: &Arc<Context>) {
    if host::state_locked() {
        let later = Arc::clone(context);
        let spawned = thread::Builder::new()
            .name("adl-provider-invalidate".into())
            .spawn(move || {
                if bump(&later) {
                    later.vscode.mcp_changed();
                }
            });
        if spawned.is_err() {
            context
                .log
                .error("The MCP definitions could not be withdrawn.");
        }
    } else if bump(context) {
        context.vscode.mcp_changed();
    }
}

/// Withdraws whatever a computation may hold, without telling VS Code. For
/// the control start-up only: nothing has been published before it ends, so
/// there is nothing to ask for again.
pub fn reset(context: &Context) {
    bump(context);
}

/// A new setup attempt (`retryBrowser`): verifies the bundle again if it had
/// failed, clears the shown failure and makes VS Code ask again.
pub fn retry_setup(context: &Arc<Context>) {
    runtime::retry(context);
    invalidate(context);
}

/// Called for every `host.changed`, after `policy` and `approval`. A policy
/// change has already been revoked by `policy`; here VS Code is told to ask
/// again after every change, because the shim discards an answer whose `seq`
/// is older than the change.
pub fn host_changed(context: &Arc<Context>, _change: &HostChange) {
    if context.state.with(|host| host.provider.started) {
        context.vscode.mcp_changed();
    }
}

pub fn shutdown(context: &Arc<Context>) {
    context.state.with(|host| host.provider.disposed = true);
}

fn folder_uris(host: &host::Host) -> String {
    host.snapshot
        .folders
        .iter()
        .map(|folder| folder.uri.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn deny(context: &Context, seq: u64, error: Option<String>) -> Computed {
    context.state.with(|host| {
        let provider = &mut host.provider;
        provider.last_error = error;
        provider.helper = None;
        provider.image_target = None;
        provider.native_runtime = false;
        provider.approval_available = false;
    });
    browser::record_in_use(context, None);
    Computed {
        seq,
        ..Computed::default()
    }
}

/// Whether window images may be granted to the application the grants name
/// (`verifyNativeImageTarget`): the pair the launch receives, exactly as it
/// is stored. A trimmed or resolved substitute must be saved first.
fn verify_image_target(
    context: &Context,
    permissions: &Permissions,
    helper_available: bool,
) -> Option<(String, String)> {
    let broad = permissions.allow_all_applications;
    let (workspace_ready, validator) = context.state.with(|host| {
        (
            host.snapshot.trusted && !host.snapshot.folders.is_empty(),
            host.provider.desktop_validator.clone(),
        )
    });
    let eligible = core::call(
        Operation::PanelPermission,
        &json!({
            "kind": "windowImages",
            "native": true,
            "platform": runtime::platform(),
            "workspaceReady": workspace_ready,
            "helperAvailable": helper_available,
            "explicitApp": broad
                || (!permissions.desktop_app_id.is_empty()
                    && settings::is_absolute_path(&permissions.desktop_app_path)),
        }),
    );
    if eligible != Ok(json!(true)) {
        return None;
    }
    if broad {
        return Some((ALL_APPLICATIONS.0.to_owned(), ALL_APPLICATIONS.1.to_owned()));
    }
    let checked = validator?(&permissions.desktop_app_id, &permissions.desktop_app_path)?;
    (checked.0 == permissions.desktop_app_id && checked.1 == permissions.desktop_app_path)
        .then_some(checked)
}

fn same_image_target(target: Option<&(String, String)>, permissions: &Permissions) -> bool {
    match target {
        Some((id, _)) if permissions.allow_all_applications => id == ALL_APPLICATIONS.0,
        Some((id, path)) => {
            *id == permissions.desktop_app_id && *path == permissions.desktop_app_path
        }
        None => false,
    }
}

/// Whether the published definition was verified for the application these
/// grants name (`hasImageTarget`).
pub fn has_image_target(context: &Context, permissions: &Permissions) -> bool {
    let target = context
        .state
        .with(|host| host.provider.image_target.clone());
    same_image_target(target.as_ref(), permissions)
}

fn compute(context: &Arc<Context>, cancel: &Cancel) -> Computed {
    // A first look that waits for nothing. Only a window that may run MCP
    // waits for the control start-up, which renews the epoch and withdraws
    // what an earlier sidecar published; the state is read after that.
    let (seq, ready) = context.state.with(|host| {
        (
            host.snapshot.seq,
            !host.provider.disposed
                && settings::current_of(host).enabled()
                && host.snapshot.trusted
                && !host.snapshot.folders.is_empty(),
        )
    });
    if ready && !control::wait_started(context, cancel) {
        return Computed {
            seq,
            cancelled: cancel.is_cancelled(),
            ..Computed::default()
        };
    }
    compute_now(context, cancel)
}

fn compute_now(context: &Arc<Context>, cancel: &Cancel) -> Computed {
    let (disposed, generation, seq, trusted, folders, cwd, settings) = context.state.with(|host| {
        (
            host.provider.disposed,
            host.provider.generation,
            host.snapshot.seq,
            host.snapshot.trusted,
            folder_uris(host),
            host.snapshot
                .folders
                .first()
                .map(|folder| folder.uri.clone()),
            settings::current_of(host),
        )
    });
    let nothing = || Computed {
        seq,
        cancelled: cancel.is_cancelled(),
        ..Computed::default()
    };
    if disposed || cancel.is_cancelled() {
        return nothing();
    }
    let initial = json!({
        "enabled": settings.enabled(),
        "trusted": trusted,
        "hasFolders": cwd.is_some(),
    });
    let refused = |reply: Result<Value, String>| match reply {
        Ok(reply) if reply["allowed"] == true => None,
        Ok(reply) => Some(reply["message"].as_str().map(str::to_owned)),
        Err(error) => Some(Some(error)),
    };
    // Disabled, untrusted and empty windows end here: the runtime bundle,
    // the control file and the browsers are not looked at.
    if let Some(message) = refused(launch_readiness(&initial)) {
        return deny(context, seq, message);
    }
    let Some(cwd) = cwd else {
        return deny(context, seq, None);
    };
    if !control::wait_started(context, cancel) {
        return nothing();
    }
    let control_path = control::control_path(context);
    let state = match crate::operation_host::initialize(&control_path) {
        Ok(state) => state,
        Err(error) => return deny(context, seq, Some(error.to_owned())),
    };
    let mut operational = initial.clone();
    operational["checkControl"] = json!(true);
    operational["epoch"] = json!(state.as_ref().map(|state| &state.epoch));
    operational["stopped"] = json!(state.as_ref().map(|state| state.stopped));
    if let Some(message) = refused(launch_readiness(&operational)) {
        return deny(context, seq, message);
    }
    let Some(epoch) = state.map(|state| state.epoch) else {
        return deny(context, seq, None);
    };
    let Ok(runtime_env) = settings::runtime_settings_env_json(&settings) else {
        return deny(
            context,
            seq,
            Some(settings::INVALID_RUNTIME_SETTINGS.to_owned()),
        );
    };
    // The check after every step that can take time (`current()`); it also
    // returns the `seq` the answer is valid for.
    let current = || {
        let now = control::read(context);
        context.state.with(|host| {
            let reply = launch_current(&json!({
                "disposed": host.provider.disposed,
                "cancelled": cancel.is_cancelled(),
                "generation": generation,
                "currentGeneration": host.provider.generation,
                "enabled": settings::current_of(host).enabled(),
                "trusted": host.snapshot.trusted,
                "epoch": epoch,
                "currentEpoch": now.as_ref().map(|state| &state.epoch),
                "stopped": now.as_ref().map(|state| state.stopped),
                "currentFolders": folder_uris(host),
                "initialFolders": folders,
            }));
            (reply == Ok(json!(true))).then_some(host.snapshot.seq)
        })
    };
    let setup_started = Instant::now();
    context.state.with(|host| host.provider.pending_setups += 1);
    let setup = (|| {
        let bundle = match runtime::wait(context, cancel) {
            Ok(bundle) => bundle,
            Err(runtime::Unavailable::Cancelled) => return Err(None),
            Err(runtime::Unavailable::Failed(message)) => return Err(Some(message)),
        };
        if current().is_none() {
            return Err(None);
        }
        let choice = browser::choice(context);
        let discovery =
            browser::discover(context, choice.as_deref(), Some(&runtime_env)).map_err(Some)?;
        Ok((bundle, discovery))
    })();
    context
        .state
        .with(|host| host.provider.pending_setups = host.provider.pending_setups.saturating_sub(1));
    let (bundle, discovery) = match setup {
        Ok(setup) => setup,
        Err(failure) => {
            if current().is_none() {
                return nothing();
            }
            let Some(message) = failure else {
                return nothing();
            };
            context.log.warn(format!(
                "startup failed_stage=runtime_resolution elapsed_ms={}",
                setup_started.elapsed().as_millis()
            ));
            // The reason names files of the extension, nothing of the user's.
            context.log.error(&message);
            return deny(context, seq, Some(message));
        }
    };
    if current().is_none() {
        return nothing();
    }
    browser::record_installed(context, discovery.installed);
    let chosen = discovery.selected;
    browser::record_in_use(context, chosen.clone());
    let helper_available = bundle.helper.is_some();
    let approval = if policy::mutation_requested(&settings)
        && policy::host_conflict(context, &settings, helper_available, true).is_none()
    {
        let approval = approval::credentials(context, &epoch);
        if current().is_none() {
            return nothing();
        }
        approval
    } else {
        None
    };
    let mut permissions = settings::mcp_permissions(&settings);
    let image_target = verify_image_target(context, &permissions, helper_available);
    if current().is_none() {
        return nothing();
    }
    if image_target.is_none() {
        permissions.allow_unredacted_images = false;
    }
    let mut env: BTreeMap<String, Option<String>> = [
        ("ADL_NATIVE_BROWSER_JAVASCRIPT", Some("1".to_owned())),
        ("ADL_APPROVAL_URL", None),
        ("ADL_APPROVAL_TOKEN", None),
        ("ADL_APPROVAL_EPOCH", None),
        ("ADL_BUNDLED_HELPER_PATH", None),
        ("ADL_BUNDLED_HELPER_SHA256", None),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    let mut set = |key: &str, value: String| {
        env.insert(key.to_owned(), Some(value));
    };
    for (key, value) in bundle.env() {
        set(key, value);
    }
    if let Some(browser) = &chosen {
        set("ADL_BROWSER_EXECUTABLE", browser.executable_path.clone());
    }
    set("ADL_MCP_PERMISSIONS", permissions.to_env_json());
    set("ADL_MCP_RUNTIME_SETTINGS", runtime_env);
    set(
        "ADL_OPERATION_CONTROL",
        control_path.to_string_lossy().into_owned(),
    );
    set("ADL_OPERATION_EPOCH", epoch.clone());
    if let Some(approval) = &approval {
        for (key, value) in approval.env() {
            set(key, value.to_owned());
        }
    }
    let command = bundle.executable.to_string_lossy().into_owned();
    let preimage = json!([command, env, [], cwd, generation]).to_string();
    let Ok(fingerprint) = launch_fingerprint(&json!({ "preimage": preimage })) else {
        return deny(context, seq, None);
    };
    let definition = Definition {
        label: "agentdesklink".into(),
        command,
        args: Vec::new(),
        env,
        version: format!(
            "{}+{}",
            context.init.extension_version,
            fingerprint.as_str().unwrap_or_default()
        ),
        cwd_folder: cwd,
    };
    // Publish and record in one step, so that a revocation is either before
    // (nothing is published) or after (it clears what is recorded here).
    let now = control::read(context);
    let published = context.state.with(|host| {
        let provider = &mut host.provider;
        let still = !provider.disposed
            && provider.generation == generation
            && now
                .as_ref()
                .is_some_and(|state| !state.stopped && state.epoch == epoch);
        if still {
            provider.last_error = None;
            provider.native_runtime = true;
            provider.approval_available = approval.is_some();
            provider.helper = bundle.helper.as_ref().map(|helper| helper.path.clone());
            provider.image_target = image_target;
        }
        still.then_some(host.snapshot.seq)
    });
    match published {
        Some(seq) if !cancel.is_cancelled() => Computed {
            seq,
            definitions: vec![definition],
            cancelled: false,
        },
        _ => nothing(),
    }
}

/// The current definitions (`provideMcpServerDefinitions`): one, or none.
/// Callers that arrive while a computation for the same generation is running
/// wait for its result instead of starting another one. May wait for the
/// runtime verification; gives up when `cancel` fires.
pub fn definitions(context: &Arc<Context>, cancel: &Cancel) -> Computed {
    loop {
        if cancel.is_cancelled() {
            return Computed {
                seq: context.seq(),
                cancelled: true,
                ..Computed::default()
            };
        }
        let (flight, leader) = context.state.with(|host| {
            let provider = &mut host.provider;
            match &provider.flight {
                Some(flight) if flight.generation == provider.generation => {
                    (Arc::clone(flight), false)
                }
                _ => {
                    let flight = Arc::new(Flight {
                        generation: provider.generation,
                        result: Mutex::new(None),
                        done: Condvar::new(),
                    });
                    provider.flight = Some(Arc::clone(&flight));
                    (flight, true)
                }
            }
        });
        if leader {
            // The flight must end even if the computation panics.
            struct Landing<'a>(&'a Arc<Context>, &'a Arc<Flight>, Option<Computed>);
            impl Drop for Landing<'_> {
                fn drop(&mut self) {
                    let result = self.2.take().unwrap_or_else(|| Computed {
                        cancelled: true,
                        ..Computed::default()
                    });
                    *self.1.result.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
                    self.1.done.notify_all();
                    self.0.state.with(|host| {
                        if host
                            .provider
                            .flight
                            .as_ref()
                            .is_some_and(|flight| Arc::ptr_eq(flight, self.1))
                        {
                            host.provider.flight = None;
                        }
                    });
                }
            }
            let mut landing = Landing(context, &flight, None);
            let computed = compute(context, cancel);
            landing.2 = Some(computed.clone());
            return computed;
        }
        let mut result = flight.result.lock().unwrap_or_else(PoisonError::into_inner);
        let joined = loop {
            if let Some(computed) = result.as_ref() {
                break computed.clone();
            }
            if cancel.is_cancelled() {
                return Computed {
                    seq: context.seq(),
                    cancelled: true,
                    ..Computed::default()
                };
            }
            result = flight
                .done
                .wait_timeout(result, Duration::from_millis(5))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        // The other caller gave up; this one has not.
        if !joined.cancelled {
            return joined;
        }
    }
}

/// `mcp.provide`, on `Lane::Provider`. Returns
/// `{"seq": n, "definitions": [{label, command, args, env, version, cwdFolder}]}`
/// where `env` values are strings or null and `cwdFolder` is the URI of the
/// first workspace folder. `seq` is the shim's value from the request; the
/// answer names the `seq` of the snapshot the definitions are valid for.
pub fn provide(context: &Arc<Context>, seq: u64, cancel: &Cancel) -> Result<Value, RpcError> {
    let computed = definitions(context, cancel);
    if cancel.is_cancelled() {
        return Err(RpcError::cancelled());
    }
    // A shim that is ahead of the snapshot used here will discard the answer
    // anyway; nothing computed for an older state is put on the wire.
    let definitions: Vec<Value> = if seq > computed.seq {
        Vec::new()
    } else {
        computed
            .definitions
            .iter()
            .map(Definition::to_json)
            .collect()
    };
    Ok(json!({"seq": computed.seq, "definitions": definitions}))
}

// ---------------------------------------------------------------------------
// What the panel shows about the definition
// ---------------------------------------------------------------------------

/// The status line of the panel (`mcpStatus`).
pub fn mcp_status(context: &Context, stopped: bool) -> String {
    if stopped {
        return "緊急停止中です。再開するまで新しい操作も実行されません。".into();
    }
    let settings = settings::current(context);
    let status = status(context);
    let (trusted, has_folders) = context
        .state
        .with(|host| (host.snapshot.trusted, !host.snapshot.folders.is_empty()));
    if let Some(conflict) =
        policy::host_conflict(context, &settings, status.helper.is_some(), false)
    {
        return conflict;
    }
    let text = if !settings.enabled() {
        "MCP は無効です。"
    } else if !trusted {
        "ワークスペースを信頼すると MCP を利用できます。"
    } else if !has_folders {
        "フォルダーを開くと MCP を利用できます。"
    } else if settings::permission_error(&settings).is_some() {
        "権限設定が無効です。修正するまですべての権限を拒否します。"
    } else if status.last_error.is_some() {
        "設定を確認してください。MCP は提供されていません。"
    } else {
        NATIVE_STATUS
    };
    text.to_owned()
}

/// The error line of the panel (`mcpError`).
pub fn mcp_error(context: &Context) -> Option<String> {
    let settings = settings::current(context);
    let status = status(context);
    policy::host_conflict(context, &settings, status.helper.is_some(), false)
        .or_else(|| settings::permission_error(&settings))
        .or(status.last_error)
}

/// The permission summary of the panel (`hooks.permissions`):
/// `{requested, effective, nativeControls}`.
pub fn panel_permissions(context: &Context, stopped: bool) -> Value {
    let settings = settings::current(context);
    let status = status(context);
    let mut summary = settings::panel_permissions(&settings, status.helper.as_deref());
    let desktop = settings::mcp_permissions(&settings);
    let workspace_ready = context
        .state
        .with(|host| host.snapshot.trusted && !host.snapshot.folders.is_empty());
    let projection = core::call(
        Operation::PanelPermission,
        &json!({
            "kind": "projection",
            "native": true,
            "helperAvailable": status.helper.is_some(),
            "approvalAvailable": status.approval_available,
            "desktopPathAbsolute": desktop.allow_all_applications
                || settings::is_absolute_path(&desktop.desktop_app_path),
            "nativeStatus": NATIVE_STATUS,
            "permissionError": settings::permission_error(&settings),
            "hostConflict": policy::host_conflict(context, &settings, status.helper.is_some(), false),
            "mode": desktop.operation_mode,
            "allOperations": desktop.allow_all_operations,
            "active": status.native_runtime && settings.enabled() && !stopped,
            "workspaceReady": workspace_ready,
            "imageTargetReady": same_image_target(status.image_target.as_ref(), &desktop),
            "imageGranted": settings.flag(Key::AllowUnredactedImages),
        }),
    );
    let Ok(projection) = projection else {
        return summary;
    };
    let reasons = projection["reasons"].clone();
    let effective = summary["effective"].as_object_mut();
    match (projection["native"].as_object(), effective) {
        (Some(native), Some(effective)) => {
            let overrides = native.get("overrides").and_then(Value::as_object);
            for (key, value) in overrides.into_iter().flat_map(Map::iter) {
                effective.insert(key.clone(), value.clone());
            }
            let app = if native.get("showDesktopApp") != Some(&json!(true)) {
                ""
            } else if desktop.allow_all_applications {
                "*"
            } else {
                desktop.desktop_app_id.as_str()
            };
            effective.insert("desktopAppId".into(), json!(app));
            effective.insert("reasons".into(), reasons);
            let controls = native.get("controls").cloned().unwrap_or(Value::Null);
            summary["nativeControls"] = controls;
        }
        (None, Some(effective)) => {
            if let (Some(Value::Array(known)), Value::Array(more)) =
                (effective.get_mut("reasons"), reasons)
            {
                known.extend(more);
            }
        }
        _ => {}
    }
    summary
}

/// Whether the panel may turn window images on for `candidate`
/// (`canEnableNativeWindowImages`): the published definition was verified for
/// that application, it still verifies, and the workspace is operational.
pub fn can_enable_window_images(context: &Context, candidate: &Permissions) -> bool {
    if !has_image_target(context, candidate) {
        return false;
    }
    let helper_available = status(context).helper.is_some();
    let Some(verified) = verify_image_target(context, candidate, helper_available) else {
        return false;
    };
    let settings = settings::current(context);
    let current = settings::mcp_permissions(&settings);
    let workspace_ready = context
        .state
        .with(|host| host.snapshot.trusted && !host.snapshot.folders.is_empty());
    has_image_target(context, &current)
        && same_image_target(Some(&verified), &current)
        && workspace_ready
        && settings.enabled()
        && !control::stopped(context)
}

#[cfg(test)]
mod tests;
