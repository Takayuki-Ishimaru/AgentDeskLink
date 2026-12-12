//! P3. What a host change revokes (replaces `revokePolicy`, the
//! configuration-change dispatch and `askHostTargetConflict` of
//! `extension.ts`).
//!
//! [`host_changed`] runs on the reader thread right after `settings`, before
//! any other module sees the change, and decides from `HostChange` (cause,
//! keys, previous snapshot) whether to revoke: it renews the operation
//! epoch, calls `approval::revoke` and `provider::invalidate`. Because it
//! runs before the next message is read, a `mcp.provide` that follows a
//! change can never publish for the old policy.
//! The host-target conflict check uses `launch::conflict` (operation 4) with
//! `Init::exec_path`.

use super::{
    approval, control,
    host::{Cause, Context, Host, HostChange, Init, Revocation},
    provider,
    settings::{self, Settings},
};
use adl_extension_core::launch_conflict;
use serde_json::json;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

/// The settings that decide what a server may do. A change of any of them
/// revokes what was handed out under the old value.
pub const POLICY_KEYS: [&str; 20] = [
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

const UNVERIFIED: &str =
    "都度承認の安全性を確認できません / Cannot verify that the approval host is protected.";

/// This module's part of `Host`.
#[derive(Default)]
pub struct State {
    /// The host-target conflict of the current settings for the approval
    /// broker, assuming a desktop helper exists. Computed when the settings
    /// change, because the check resolves paths and `approval_facts` runs
    /// under the state lock.
    broker_conflict: Option<String>,
}

fn refresh_broker_conflict(context: &Context) {
    let settings = settings::current(context);
    let conflict = host_conflict(context, &settings, true, true);
    context
        .state
        .with(|host| host.policy.broker_conflict = conflict);
}

/// Tells the approval broker what a request may name. Registered by
/// [`start`]; the broker calls it under the state lock for every request.
struct Gate;

impl approval::Gate for Gate {
    fn facts(&self, host: &Host, init: &Init, epoch: &str) -> approval::Facts {
        approval_facts(host, init, epoch)
    }
}

pub fn start(context: &Arc<Context>) {
    refresh_broker_conflict(context);
    approval::set_gate(context, Arc::new(Gate));
}

/// The facts for a request that names `epoch`. It runs under the state lock
/// for every request, so it reads no file: the operation state is the one
/// the control watcher last saw.
pub fn approval_facts(host: &Host, _init: &Init, epoch: &str) -> approval::Facts {
    let settings = settings::current_of(host);
    let resolved = settings::resolve_permissions(&settings);
    let helper = provider::helper_of(host).is_some();
    let conflict = mutation_requested(&settings) && helper && host.policy.broker_conflict.is_some();
    // The old `contextCurrent`: MCP is enabled, the workspace is trusted and
    // has a folder, the permission settings are valid, operations are not
    // stopped, `epoch` is the operation epoch, and the native target cannot
    // operate the approval host.
    let current = settings.enabled()
        && host.snapshot.trusted
        && !host.snapshot.folders.is_empty()
        && resolved.error.is_none()
        && control::last_of(host).is_some_and(|state| !state.stopped && state.epoch == epoch)
        && !conflict;
    approval::Facts {
        current,
        owner: host
            .snapshot
            .folders
            .iter()
            .map(|folder| folder.uri.as_str())
            .collect::<Vec<_>>()
            .join("
"),
        applications: if helper && !resolved.grants.desktop_app_id.is_empty() {
            vec![resolved.grants.desktop_app_id.clone()]
        } else {
            Vec::new()
        },
        all_origins: resolved.grants.allow_all_browser_origins,
        origins: resolved.grants.browser_origins,
    }
}

/// Whether a change touches the policy. Folder and trust changes always do.
pub fn affects_policy(change: &HostChange) -> bool {
    match change.cause {
        Cause::Config => change
            .keys
            .iter()
            .any(|key| POLICY_KEYS.contains(&key.as_str())),
        Cause::Folders | Cause::Trust => true,
    }
}

/// Withdraws everything handed out under the current policy (`revokePolicy`):
/// a fresh operation epoch (running servers stop being current), no approval
/// tickets, grants or credentials, and no published definition. Complete
/// when it returns; never waits for the shim.
pub fn revoke(context: &Arc<Context>, cause: Revocation) {
    if let Err(error) = control::rotate(context) {
        // The file then reads as stopped or keeps its epoch; either way the
        // steps below still withdraw what this process handed out.
        context
            .log
            .warn(format!("Operation control could not be renewed: {error}"));
    }
    // The AI client registrations are revoked by `clients::host_changed`,
    // which runs next and covers the same keys (`REVOKE_KEYS`).
    approval::revoke(context, cause);
    provider::invalidate(context);
}

pub fn host_changed(context: &Arc<Context>, change: &HostChange) {
    refresh_broker_conflict(context);
    if affects_policy(change) {
        revoke(
            context,
            match change.cause {
                Cause::Config => Revocation::Config,
                Cause::Folders => Revocation::Folders,
                Cause::Trust => Revocation::Trust,
            },
        );
    }
}

/// Whether a write could need an approval at all (`nativeMutationRequested`).
pub fn mutation_requested(settings: &Settings) -> bool {
    settings.operation_mode() == "ask" || settings.allow_all_operations()
}

fn canonical(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    absolute.canonicalize().unwrap_or(absolute)
}

/// The macOS application bundle that contains `path`, if any.
fn app_bundle(path: &Path) -> Option<PathBuf> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if let Component::Normal(name) = component
            && name.to_string_lossy().to_lowercase().ends_with(".app")
        {
            return Some(canonical(&current));
        }
    }
    None
}

/// The last path element, for either separator (the setting may come from
/// another platform).
fn base_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
}

/// Ask approvals must never be actionable by a native target that can click
/// the host's modal (`askHostTargetConflict`). Returns the message to show,
/// or `None` when there is no conflict.
///
/// `for_broker` asks whether the approval host may be handed to the server at
/// all. The runtime also uses it for the human handoff at the All tier, so a
/// target that can operate the host must not receive it there either.
pub fn host_conflict(
    context: &Context,
    settings: &Settings,
    helper_available: bool,
    for_broker: bool,
) -> Option<String> {
    if !mutation_requested(settings) || !helper_available {
        return None;
    }
    let mut input = json!({
        "allowAllOperations": !for_broker && settings.allow_all_operations(),
        "allowAllApplications": settings.allow_all_applications(),
        "operationMode": if for_broker { "ask" } else { settings.operation_mode() },
        "appId": settings.desktop_app_id(),
        "appPath": settings.desktop_app_path(),
        "remote": context.init.remote_name.as_deref().is_some_and(|name| !name.is_empty()),
    });
    let message = |reply: &serde_json::Value| reply["message"].as_str().map(str::to_owned);
    let Ok(first) = launch_conflict(&input) else {
        return Some(UNVERIFIED.to_owned());
    };
    if first["probe"] != true {
        return message(&first);
    }
    let host_exe = canonical(Path::new(&context.init.exec_path));
    let target_exe = canonical(Path::new(settings.desktop_app_path()));
    let text = |path: &Path| path.to_string_lossy().into_owned();
    input["paths"] = json!({
        "hostExe": text(&host_exe),
        "targetExe": text(&target_exe),
        "hostBundle": app_bundle(&host_exe).as_deref().map(text),
        "targetBundle": app_bundle(&target_exe).as_deref().map(text),
        "hostBaseName": base_name(&text(&host_exe)),
        "targetBaseName": base_name(settings.desktop_app_path()),
    });
    match launch_conflict(&input) {
        Ok(reply) => message(&reply),
        Err(_) => Some(UNVERIFIED.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::{
        host::ConfigTarget,
        settings::{self, KEY_NAMES, Key},
        testing::{Call, FakeVsCode},
    };
    use serde_json::{Value, json};
    use std::fs;

    fn harness(
        remote: Option<&str>,
        exec: &Path,
    ) -> (Arc<FakeVsCode>, Arc<Context>, tempfile::TempDir) {
        let fake = FakeVsCode::new();
        for key in KEY_NAMES {
            fake.declare(key, Value::Null);
        }
        fake.declare("nodePath", Value::Null);
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().canonicalize().unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = path.to_string_lossy().into_owned();
            init.remote_name = remote.map(str::to_owned);
            init.exec_path = exec.to_string_lossy().into_owned();
        });
        settings::start(&context);
        provider::start(&context);
        (fake, context, storage)
    }

    fn ask(app_id: &str, app_path: &str) -> Settings {
        Settings::default()
            .with(Key::OperationMode, json!("ask"))
            .with(Key::BrowserOrigins, json!(["https://example.com"]))
            .with(Key::DesktopAppId, json!(app_id))
            .with(Key::DesktopAppPath, json!(app_path))
    }

    // Replaces contract.test.cjs: "Ask broker is withheld when physical native
    // control targets the VS Code host", "Ask broker is withheld when a
    // semantic-only native target is the VS Code host" and the conflict half
    // of "native VSIX passes its verified desktop helper while excluding the
    // editor from approval".
    #[test]
    fn a_native_target_that_is_the_host_conflicts_with_ask_approvals() {
        let directory = tempfile::tempdir().unwrap();
        let exec = directory
            .path()
            .join(if cfg!(windows) { "Code.exe" } else { "code" });
        fs::write(&exec, "host").unwrap();
        let other = directory.path().join("fixture-app.exe");
        fs::write(&other, "app").unwrap();
        let exec_text = exec.to_string_lossy().into_owned();
        let other_text = other.to_string_lossy().into_owned();
        let (_fake, context, _storage) = harness(None, &exec);

        // The same executable, with or without physical input.
        for physical in [true, false] {
            let settings = ask("host-app", &exec_text)
                .with(Key::AllowPhysicalInput, json!(physical))
                .with(Key::AllowUnredactedImages, json!(physical));
            let conflict = host_conflict(&context, &settings, true, false).unwrap();
            assert!(
                conflict.contains("native target can control the VS Code host"),
                "{conflict}"
            );
            assert!(conflict.contains("click its approval dialog"));
            assert_eq!(
                host_conflict(&context, &settings, true, true),
                Some(conflict)
            );
        }
        // A known host identifier, whatever the path.
        let by_id = ask("com.microsoft.vscode", &other_text);
        assert!(host_conflict(&context, &by_id, true, false).is_some());
        // Another application is no conflict.
        // (An id that is the target's file name is treated as the host's when
        // the host has an editor's name, so the id here is a different one.)
        let safe = ask("fixture", &other_text);
        assert_eq!(host_conflict(&context, &safe, true, false), None);
        assert_eq!(host_conflict(&context, &safe, true, true), None);
        // Without a helper nothing can operate the host.
        assert_eq!(
            host_conflict(&context, &ask("host-app", &exec_text), false, true),
            None
        );

        // At the All tier no approval is asked, so the panel reports nothing,
        // but the approval host is still withheld from the server.
        let all = ask("com.microsoft.vscode", &exec_text)
            .with(Key::OperationMode, json!("standard"))
            .with(Key::AllowAllOperations, json!(true));
        assert_eq!(host_conflict(&context, &all, true, false), None);
        assert!(host_conflict(&context, &all, true, true).is_some());

        // "All applications" always includes the host.
        let broad = ask("", "").with(Key::AllowAllApplications, json!(true));
        let message = host_conflict(&context, &broad, true, true).unwrap();
        assert!(message.contains("All applications"), "{message}");

        // Read-only and standard tiers ask for nothing.
        let read_only = ask("host-app", &exec_text).with(Key::OperationMode, json!("standard"));
        assert_eq!(host_conflict(&context, &read_only, true, true), None);
    }

    // Replaces contract.test.cjs: "Ask broker is withheld when physical native
    // control targets the VS Code host" (the remote half).
    #[test]
    fn a_remote_extension_host_cannot_identify_the_target() {
        let (_fake, context, _storage) =
            harness(Some("ssh-remote+example"), Path::new("/vscode/code"));
        let settings = ask("remote-app", "/apps/remote-app");
        let message = host_conflict(&context, &settings, true, true).unwrap();
        assert!(
            message.contains("remote extension host cannot safely identify"),
            "{message}"
        );
        let (_fake, local, _storage) = harness(Some(""), Path::new("/vscode/code"));
        assert_eq!(
            host_conflict(&local, &ask("fixture", "/apps/remote-app"), true, true),
            None
        );
    }

    #[test]
    fn a_shared_application_bundle_is_a_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let bundle = directory
            .path()
            .join("Visual Studio Code.app")
            .join("Contents");
        fs::create_dir_all(bundle.join("MacOS")).unwrap();
        fs::create_dir_all(bundle.join("Frameworks")).unwrap();
        let host = bundle.join("MacOS").join("Electron");
        let helper = bundle.join("Frameworks").join("Code Helper");
        fs::write(&host, "host").unwrap();
        fs::write(&helper, "helper").unwrap();
        assert_eq!(
            app_bundle(&canonical(&host)),
            Some(canonical(&directory.path().join("Visual Studio Code.app")))
        );
        let (_fake, context, _storage) = harness(None, &host);
        let settings = ask("some.bundle.id", &helper.to_string_lossy());
        assert!(host_conflict(&context, &settings, true, true).is_some());
        assert_eq!(base_name("C:\\Apps\\Tool.exe"), "Tool.exe");
        assert_eq!(base_name("/Applications/Tool.app/"), "Tool.app");
    }

    // What P4's gate reports (the old `canApprove` callback of
    // `ApprovalBroker.create` in extension.ts). Replaces the context half of
    // contract.test.cjs: "an approval from a dialog opened before a permission
    // change cannot be consumed", "site grants end on settings, emergency
    // stop, folder and trust changes, by the clock and from the panel" and
    // "approval and standing grants work for unregistered sites with All
    // URLs, and narrow immediately when it is off".
    #[test]
    fn approval_facts_follow_the_settings_the_control_state_and_the_epoch() {
        let directory = tempfile::tempdir().unwrap();
        let exec = directory.path().join("Code.exe");
        fs::write(&exec, "host").unwrap();
        let (fake, context, _storage) = harness(None, &exec);
        start(&context);
        control::start_for_test(&context);
        let facts = |epoch: &str| {
            context
                .state
                .with(|host| approval_facts(host, &context.init, epoch))
        };
        let epoch = || control::read(&context).unwrap().epoch;
        let set = |key: &str, value: Value| fake.user_sets(key, value, ConfigTarget::Workspace);
        // The harness is a fresh installation; narrow its broad defaults.
        set("allowAllBrowserOrigins", json!(false));
        set("enabled", json!(false));
        assert!(!facts(&epoch()).current);
        set("enabled", json!(true));
        set("operationMode", json!("ask"));
        set(
            "browserOrigins",
            json!(["https://Example.com/", "https://other.example"]),
        );
        let now = facts(&epoch());
        assert!(now.current);
        assert_eq!(now.owner, "file:///workspace");
        assert_eq!(
            now.origins,
            ["https://example.com", "https://other.example"]
        );
        assert!(!now.all_origins);
        assert!(now.applications.is_empty());
        // An older epoch is not current.
        let old = epoch();
        set("allowAllBrowserOrigins", json!(true));
        assert!(!facts(&old).current);
        assert!(facts(&epoch()).all_origins);
        // Narrowing takes effect at once.
        set("allowAllBrowserOrigins", json!(false));
        set("browserOrigins", json!(["https://other.example"]));
        assert_eq!(facts(&epoch()).origins, ["https://other.example"]);
        // Invalid permission settings.
        set("browserOrigins", json!(["https://example.com/path"]));
        let invalid = facts(&epoch());
        assert!(!invalid.current && invalid.origins.is_empty());
        set("browserOrigins", json!(["https://example.com"]));
        assert!(facts(&epoch()).current);
        // Stopped, and resumed with a new epoch.
        let cancel = crate::extension_host::host::Cancel::new();
        control::emergency_stop(&context, &cancel).unwrap();
        assert!(!facts(&epoch()).current);
        control::resume(&context, &cancel).unwrap();
        assert!(facts(&epoch()).current);
        // Folders decide the owner; without one nothing is current.
        fake.set_folders(&["/workspace", "/other"]);
        assert_eq!(facts(&epoch()).owner, "file:///workspace\nfile:///other");
        fake.set_folders(&[]);
        assert!(!facts(&epoch()).current);
        fake.set_folders(&["/workspace"]);
        fake.set_trusted(false);
        assert!(!facts(&epoch()).current);
        fake.set_trusted(true);
        assert!(facts(&epoch()).current);
        // The editor as the target: the conflict is known, and counts as soon
        // as a definition with a desktop helper is published (none is here).
        set("desktopAppId", json!("com.microsoft.vscode"));
        set("desktopAppPath", json!(exec.to_string_lossy()));
        assert!(
            context
                .state
                .with(|host| host.policy.broker_conflict.is_some())
        );
        assert!(facts(&epoch()).current);
        assert!(facts(&epoch()).applications.is_empty());
    }

    fn changes(fake: &FakeVsCode) -> usize {
        fake.take_calls()
            .iter()
            .filter(|call| matches!(call, Call::McpChanged))
            .count()
    }

    // Replaces contract.test.cjs: the configuration-change dispatch behind
    // "provider versions stay stable across reads and change only when MCP
    // settings refresh" (a removed setting revokes nothing), "consequential
    // label lists are trusted window settings ... a change revokes the
    // policy", "the proxy hostname mode is saved in the workspace, passed to
    // the server with the runtime settings and revokes the policy" and "site
    // grants end on settings, emergency stop, folder and trust changes ..."
    // (the epoch side; the grants are P4's).
    #[test]
    fn policy_settings_folders_and_trust_renew_the_epoch_and_other_settings_do_not() {
        let (fake, context, _storage) = harness(None, Path::new("/vscode/code"));
        control::start_for_test(&context);
        let mut epoch = control::read(&context).unwrap().epoch;
        changes(&fake);
        let mut renewed = |what: &str, expected: bool| {
            let now = control::read(&context).unwrap();
            assert!(!now.stopped);
            assert_eq!(now.epoch != epoch, expected, "{what}");
            epoch = now.epoch;
        };
        for key in POLICY_KEYS {
            let value = match key {
                "sessionIdleMinutes" => json!(30),
                "browserProxyServer" | "desktopAppId" | "desktopAppPath" => json!("x"),
                "operationMode" => json!("ask"),
                key if key.ends_with("Origins") || key.ends_with("Labels") => {
                    json!(["https://example.com"])
                }
                _ => json!(true),
            };
            fake.user_sets(key, value, ConfigTarget::Workspace);
            renewed(key, true);
            assert!(changes(&fake) > 0, "{key}");
        }
        for key in ["syncClients", "autoUpdate", "checkForUpdates", "nodePath"] {
            fake.user_sets(key, json!(true), ConfigTarget::Global);
            renewed(key, false);
        }
        fake.set_folders(&["/workspace", "/other"]);
        renewed("folders", true);
        fake.set_trusted(false);
        renewed("trust", true);
        // The settings every later hook sees are already the new ones.
        assert_eq!(settings::current(&context).operation_mode(), "ask");
    }

    // Replaces contract.test.cjs: "stop command and sidebar revoke definitions
    // ..." (a policy change during a stop keeps the stop).
    #[test]
    fn a_policy_change_keeps_an_emergency_stop() {
        let (fake, context, _storage) = harness(None, Path::new("/vscode/code"));
        control::start_for_test(&context);
        control::emergency_stop(&context, &crate::extension_host::host::Cancel::new()).unwrap();
        let halted = control::read(&context).unwrap();
        fake.user_sets("operationMode", json!("standard"), ConfigTarget::Workspace);
        let now = control::read(&context).unwrap();
        assert!(now.stopped);
        assert_ne!(now.epoch, halted.epoch);
    }
}
