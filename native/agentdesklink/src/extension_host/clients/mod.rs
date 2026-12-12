//! P6. External AI clients (replaces `ai-clients.ts`, `client-manager.ts`,
//! `client-launcher.ts`, `config-fs.ts`).
//!
//! | File | Responsibility |
//! |---|---|
//! | `detect` | Which clients are installed (uses `PATH` and `HOME`) |
//! | `config` | JSONC and TOML edits through `adl_extension_core::client_config` |
//! | `manager` | Ownership, synchronisation, revocation, arbitration between windows |
//! | `descriptor` | The managed runtime and its launch descriptor |
//! | `external` | `ai-clients-control.json` (hold and resume) and the read of `operations.json` |
//! | `launch` | The launch the registrations start (the first MCP definition) |
//!
//! All slow work runs on `Lane::Clients`; the revocation that must be
//! immediate (a descriptor rewritten as disabled with a new generation) runs
//! on the thread that notices the change, which for a host change is the
//! reader thread, before the next message is looked at.
//!
//! # For the other packages
//!
//! * `policy` (P3), when it revokes because a permission changed, calls
//!   [`revoke_all`] (`clients.revoke(true)` of `revokePolicy`). `host_changed`
//!   below already revokes for the keys of the old `revokePolicy` list, folder
//!   changes and trust changes by itself; a second call is harmless.
//! * `control` (P3), when it sees `operations.json` change (the 100 ms
//!   watcher), calls [`control_changed`] (`controlChanged` of `extension.ts`).
//! * `panel` (P5) renders [`state`] (`clientState` of `PanelHooks`), calls
//!   `set_all_enabled` / `refresh` for its buttons and [`register_again`]
//!   after a tier change. The manager asks the panel for a new render through
//!   `Env::changed` whenever its rows, busy flag or error change.
//!
//! # Test seams (debug builds only)
//!
//! The environment variables listed in `seams` (a hermetic machine, the launch
//! file that stands in for the MCP definition, gates between two steps, a
//! placeholder runtime). Release builds read none of them.

pub mod config;
pub mod descriptor;
pub mod detect;
pub mod external;
pub mod launch;
pub mod manager;
#[cfg(debug_assertions)]
pub mod seams;

use super::{
    approval,
    host::{Cancel, Cause, ConfigTarget, Context, Host, HostChange, Lane, Revocation},
    panel, provider,
    wire::RpcError,
};
use adl_extension_core::client_config::DetectOptions;
use descriptor::HostDescriptorFiles;
use manager::{Env, Launch, Manager, Row};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Weak},
};

/// The settings whose change ended the old `revokePolicy` (and so every
/// window's registration).
const REVOKE_KEYS: [&str; 20] = [
    "enabled",
    "sessionIdleMinutes",
    "browserHeadless",
    "browserProxyServer",
    "browserProxyConnectByHostname",
    "operationMode",
    "browserOrigins",
    "desktopAppId",
    "desktopAppPath",
    "allowAllOperations",
    "allowAllBrowserOrigins",
    "allowAllApplications",
    "allowPhysicalInput",
    "browserResourceOrigins",
    "allowPersonalData",
    "allowUnredactedImages",
    "allowLoopback",
    "allowPrivateNetwork",
    "consequentialAllowLabels",
    "consequentialDenyLabels",
];

/// The settings whose change synchronises the registrations again.
const SYNC_KEYS: [&str; 21] = [
    "enabled",
    "syncClients",
    "sessionIdleMinutes",
    "browserHeadless",
    "browserProxyServer",
    "browserProxyConnectByHostname",
    "operationMode",
    "browserOrigins",
    "desktopAppId",
    "desktopAppPath",
    "allowAllOperations",
    "allowAllBrowserOrigins",
    "allowAllApplications",
    "allowPhysicalInput",
    "browserResourceOrigins",
    "allowPersonalData",
    "allowUnredactedImages",
    "allowLoopback",
    "allowPrivateNetwork",
    "consequentialAllowLabels",
    "consequentialDenyLabels",
];

/// This module's part of `Host`: the manager and the bulk-change flag.
#[derive(Default)]
pub struct State {
    manager: Option<Arc<Manager>>,
    /// The bulk enable or disable is writing `enabled` and `syncClients`
    /// itself; the host changes it causes must not start a sync of their own.
    bulk_changing: bool,
}

/// What the panel shows about the clients (`clientState` of `PanelHooks`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientState {
    pub rows: Vec<Row>,
    pub busy: bool,
    pub error: String,
    /// The owner of the registrations, empty when there is none.
    pub owner: String,
}

impl ClientState {
    pub fn to_json(&self) -> Value {
        let rows: Vec<Value> = self
            .rows
            .iter()
            .map(|row| {
                json!({
                    "id": row.info.id, "name": row.info.name,
                    "configPath": row.info.config_path.to_string_lossy(),
                    "format": row.info.format, "detected": row.info.detected,
                    "reason": row.info.reason, "status": row.status, "message": row.message,
                })
            })
            .collect();
        json!({"rows": rows, "busy": self.busy, "error": self.error, "owner": self.owner})
    }
}

// ---------------------------------------------------------------------------
// The host side of the manager
// ---------------------------------------------------------------------------

struct HostEnv {
    context: Weak<Context>,
}

fn storage(context: &Context) -> PathBuf {
    PathBuf::from(&context.init.global_storage_path)
}

fn operations_path(context: &Context) -> PathBuf {
    storage(context).join("operations.json")
}

fn external_path(context: &Context) -> PathBuf {
    storage(context).join("ai-clients-control.json")
}

fn setting_true(host: &Host, key: &str) -> bool {
    host.snapshot
        .config
        .get(key)
        .is_some_and(|setting| setting.value == Value::Bool(true))
}

fn owner_of(host: &Host) -> String {
    host.snapshot
        .folders
        .iter()
        .map(|folder| folder.uri.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

impl Env for HostEnv {
    fn detect_options(&self) -> DetectOptions {
        match self.context.upgrade() {
            Some(context) => detect::options(&context.init.extensions),
            None => DetectOptions::default(),
        }
    }

    fn owner(&self) -> String {
        self.context
            .upgrade()
            .map(|context| context.state.with(|host| owner_of(host)))
            .unwrap_or_default()
    }

    fn can_enable(&self) -> bool {
        let Some(context) = self.context.upgrade() else {
            return false;
        };
        context.state.with(|host| {
            setting_true(host, "enabled") && host.snapshot.trusted && !host.snapshot.folders.is_empty()
        }) && external::running(&operations_path(&context))
            && external::allows(&external_path(&context))
    }

    fn launch(&self, cancel: &Cancel) -> Result<Option<Launch>, String> {
        let context = self.context.upgrade().ok_or("closed")?;
        #[cfg(debug_assertions)]
        if let Some(result) = launch::test_launch(cancel) {
            return result;
        }
        launch::from_provider(&context, cancel)
    }

    fn changed(&self) {
        if let Some(context) = self.context.upgrade() {
            panel::refresh(&context);
        }
    }

    fn log(&self, line: &str) {
        if let Some(context) = self.context.upgrade() {
            context.log.warn(line);
        }
    }
}

fn manager(context: &Context) -> Option<Arc<Manager>> {
    context.state.with(|host| host.clients.manager.clone())
}

fn sync_clients_on(context: &Context) -> bool {
    context.state.with(|host| setting_true(host, "syncClients"))
}

/// `syncClients()` of `extension.ts`: the registrations follow `enabled`, as
/// long as external clients are allowed. Revokes now, on this thread, and
/// queues the rest on the clients lane.
fn queue_sync(context: &Arc<Context>, manager: &Arc<Manager>, enabled: bool, take: bool) {
    let ticket = manager.begin(enabled, take);
    let (manager, job) = (Arc::clone(manager), Arc::clone(context));
    context.lanes.spawn(Lane::Clients, move || {
        manager.run(ticket, &job.stopping);
    });
}

fn queue_follow_settings(context: &Arc<Context>, manager: &Arc<Manager>) {
    let enabled = context.state.with(|host| setting_true(host, "enabled"))
        && external::allows(&external_path(context));
    queue_sync(context, manager, enabled, false);
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

/// Creates the manager (which looks at the machine) and, as at activation,
/// follows the settings: registered while `syncClients`, otherwise
/// unregistered if this window still owns the registrations.
pub fn start(context: &Arc<Context>) {
    #[cfg(debug_assertions)]
    seams::announce();
    let env: Arc<dyn Env> = Arc::new(HostEnv {
        context: Arc::downgrade(context),
    });
    let manager = Manager::new(
        env,
        &storage(context),
        config::host_files(),
        Arc::new(HostDescriptorFiles),
        Arc::new(descriptor::install_runtime),
    );
    context
        .state
        .with(|host| host.clients.manager = Some(Arc::clone(&manager)));
    if sync_clients_on(context) {
        queue_follow_settings(context, &manager);
    } else if manager.owner().is_some_and(|owner| owner == manager_owner(context)) {
        queue_sync(context, &manager, false, false);
    }
}

fn manager_owner(context: &Context) -> String {
    context.state.with(|host| owner_of(host))
}

/// Revokes every window's registration now (`clients.revoke(true)`).
pub fn revoke_all(context: &Arc<Context>) {
    if let Some(manager) = manager(context)
        && let Err(error) = manager.revoke(true)
    {
        context.log.warn(format!(
            "AI クライアントの接続を失効できませんでした: {error} / Could not revoke the AI client registrations: {error}"
        ));
    }
}

/// `controlChanged` of `extension.ts`: the emergency stop changed, so the
/// registrations are synchronised again if they follow the settings.
pub fn control_changed(context: &Arc<Context>) {
    if let Some(manager) = manager(context)
        && sync_clients_on(context)
    {
        queue_follow_settings(context, &manager);
    }
}

fn affects(change: &HostChange, keys: &[&str]) -> bool {
    change.keys.is_empty() || change.keys.iter().any(|key| keys.contains(&key.as_str()))
}

/// What the old event handlers did, in order: a change of folders or trust
/// revokes every registration; a change of a permission setting revokes and a
/// change of any setting that reaches the registrations (not made by the bulk
/// action itself) synchronises.
pub fn host_changed(context: &Arc<Context>, change: &HostChange) {
    let Some(manager) = manager(context) else {
        return;
    };
    match change.cause {
        Cause::Folders => {
            revoke_all(context);
            let job = Arc::clone(&manager);
            context.lanes.spawn(Lane::Clients, move || job.detect());
        }
        Cause::Trust => {
            revoke_all(context);
            if sync_clients_on(context) {
                queue_follow_settings(context, &manager);
            }
        }
        Cause::Config => {
            if affects(change, &REVOKE_KEYS) {
                revoke_all(context);
            }
            let bulk = context.state.with(|host| host.clients.bulk_changing);
            if !bulk && affects(change, &SYNC_KEYS) {
                if sync_clients_on(context) {
                    queue_follow_settings(context, &manager);
                } else if manager.owner().is_some_and(|owner| owner == manager_owner(context)) {
                    queue_sync(context, &manager, false, false);
                }
            }
        }
    }
}

fn failed(message: impl Into<String>) -> RpcError {
    RpcError::failed(message.into())
}

fn set_bulk_changing(context: &Context, value: bool) {
    context.state.with(|host| host.clients.bulk_changing = value);
}

/// `agentdesklink.enableAllClients` / `disableAllClients`
/// (`setAllClientsEnabled` of `extension.ts`), on `Lane::Clients`.
///
/// Order: hold the external clients (stopped), revoke approvals and every
/// registration, persist `enabled` and `syncClients` in the workspace, resume
/// the hold only if nobody changed it meanwhile, republish the MCP definition
/// and synchronise as the owner. A failure of the synchronisation itself is
/// shown in [`state`], not returned.
pub fn set_all_enabled(
    context: &Arc<Context>,
    enabled: bool,
    cancel: &Cancel,
) -> Result<(), RpcError> {
    let manager = manager(context).ok_or_else(RpcError::unavailable)?;
    let (trusted, has_folder) = context
        .state
        .with(|host| (host.snapshot.trusted, !host.snapshot.folders.is_empty()));
    if enabled && (!trusted || !has_folder) {
        return Err(failed("信頼できるフォルダーを開いてください。 / Open a trusted folder."));
    }
    if enabled && !external::running(&operations_path(context)) {
        return Err(failed("操作を再開してから有効にしてください。 / Resume operations before enabling."));
    }
    let hold = external::hold(&external_path(context)).map_err(failed)?;
    approval::revoke(context, Revocation::Config);
    // Revoke before persisting settings, including when saving fails.
    manager.revoke_waiting(true).map_err(failed)?;
    if !context.state.with(|host| host.snapshot.folders.is_empty()) {
        set_bulk_changing(context, true);
        let saved = [("enabled", enabled), ("syncClients", enabled)]
            .into_iter()
            .try_for_each(|(key, value)| {
                if cancel.is_cancelled() {
                    return Err(RpcError::cancelled());
                }
                context
                    .vscode
                    .config_update(key, &Value::Bool(value), ConfigTarget::Workspace)
            });
        set_bulk_changing(context, false);
        saved?;
    }
    if cancel.is_cancelled() {
        return Err(RpcError::cancelled());
    }
    if enabled && !external::resume(&external_path(context), &hold.epoch) {
        return Ok(());
    }
    provider::invalidate(context);
    manager.sync(enabled, true, cancel);
    Ok(())
}

/// `agentdesklink.refreshClients`: looks at the machine again and, if the
/// registrations follow the settings, synchronises them.
pub fn refresh(context: &Arc<Context>, cancel: &Cancel) -> Result<(), RpcError> {
    let manager = manager(context).ok_or_else(RpcError::unavailable)?;
    manager.detect();
    if sync_clients_on(context) {
        let enabled = context.state.with(|host| setting_true(host, "enabled"))
            && external::allows(&external_path(context));
        manager.sync(enabled, false, cancel);
    }
    Ok(())
}

/// `clients.sync(true, true)` of the old `setOperationMode`: this window
/// changed the permission tier (which revoked the registrations) and
/// registers them again with the new permissions, as their owner. On
/// `Lane::Clients`. A failure is shown in [`state`], not returned.
pub fn register_again(context: &Arc<Context>, cancel: &Cancel) -> Result<(), RpcError> {
    let manager = manager(context).ok_or_else(RpcError::unavailable)?;
    manager.sync(true, true, cancel);
    Ok(())
}

/// The rows, busy flag, error and owner for the panel.
pub fn state(context: &Context) -> Option<ClientState> {
    let manager = manager(context)?;
    Some(ClientState {
        rows: manager.rows(),
        busy: manager.busy(),
        error: manager.error(),
        owner: manager.owner().unwrap_or_default(),
    })
}

/// Ends every run in flight: nothing is published after this. The
/// registrations stay (they outlive the window); the next sidecar of this
/// window synchronises them again.
pub fn shutdown(context: &Arc<Context>) {
    if let Some(manager) = manager(context) {
        manager.dispose();
    }
}
