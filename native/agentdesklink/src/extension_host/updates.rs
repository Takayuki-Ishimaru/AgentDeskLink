//! P7. Updates (replaces `updates.ts`, `update-source.ts`, `update-host.ts`).
//!
//! Checks 5 seconds after start and every 6 hours on a thread timed by
//! `Context::stopping`, honours the staged rollout, downloads and verifies
//! through `crate::update_host`, installs with `HostAction::InstallVsix` and
//! offers `HostAction::ReloadWindow`. Work runs on `Lane::Updates`; nothing
//! touches the network while updates are disabled.
//!
//! # Rules kept from `updates.ts`
//!
//! * `checkForUpdates` off: no request at all, for the timer and for the
//!   command. `autoUpdate` off: the release is announced, never downloaded.
//! * The staged rollout applies to automatic checks only; a manual check gets
//!   the newest release at once.
//! * Download, SHA-256 and package verification happen before the install; a
//!   mismatch is a failed check, never an install.
//! * Changing either setting, `$/cancel` of the command and `shutdown` cancel
//!   the run at its current stage (metadata, download, before the install).
//!   Nothing is installed after a cancellation. The install call itself
//!   cannot be interrupted, the shim answers it within its 120 s timeout.
//! * The staged file is deleted as soon as `installVsix` returned, before the
//!   reload prompt is shown, and the prompt never holds up the lane.
//!
//! # Concurrency
//!
//! All checks run on `Lane::Updates`, one at a time and in order, so a retry
//! can never overlap the run it follows: a manual check that arrives while a
//! cancelled run is still winding down starts when that run ended and then
//! reads the new settings. At most one automatic check is queued at a time.
//! Unlike `updates.ts`, two overlapping manual checks are not merged into one
//! metadata request; the second one runs after the first (and returns at once
//! when the first one installed an update).

use super::{
    core::{self, Operation},
    host::{Cancel, Cause, Context, Host, HostAction, HostChange, Lane, Level, UiItem, UiMessage},
    panel,
    wire::RpcError,
};
use crate::update_host::{self, Candidate, Transport};
use serde_json::json;
use std::{
    sync::{Arc, atomic::AtomicBool},
    thread,
    time::Duration,
};

const START_DELAY: Duration = Duration::from_secs(5);
const PERIOD: Duration = Duration::from_secs(6 * 60 * 60);
const RELOAD: &str = "再読み込み";
const FAILED: &str = "GitHub から更新を確認できませんでした。時間をおいて再度お試しください。";

/// This module's part of `Host`: status text, the running check, the
/// version that was installed.
#[derive(Default)]
pub struct State {
    status: Option<String>,
    installed: Option<String>,
    /// Cancels the check that is running now.
    run: Option<(u64, Cancel)>,
    runs: u64,
    last_notified: Option<String>,
    auto_queued: bool,
    #[cfg(test)]
    transport: Option<Arc<dyn Transport>>,
}

/// The two settings this module reads. The shim always sends both (the
/// manifest declares them, default true); a snapshot without them means no
/// manifest is behind it, and then nothing may touch the network.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Switches {
    check: bool,
    auto: bool,
}

fn switches(host: &Host) -> Switches {
    let flag = |key: &str| {
        host.snapshot
            .config
            .get(key)
            .and_then(|setting| setting.value.as_bool())
            .unwrap_or(false)
    };
    Switches {
        check: flag("checkForUpdates"),
        auto: flag("autoUpdate"),
    }
}

fn transport(context: &Context) -> Arc<dyn Transport> {
    #[cfg(test)]
    if let Some(transport) = context.state.with(|host| host.updates.transport.clone()) {
        return transport;
    }
    let _ = context;
    update_host::transport()
}

/// Replaces the network by a scripted transport.
#[cfg(test)]
pub fn set_transport_for_test(context: &Context, transport: Arc<dyn Transport>) {
    context
        .state
        .with(|host| host.updates.transport = Some(transport));
}

/// The text of the status line the panel shows (`UpdateChecker.status`).
pub fn status(context: &Context) -> String {
    context.state.with(|host| {
        if let Some(version) = &host.updates.installed {
            return format!("v{version} に更新済みです。再読み込みすると反映されます。");
        }
        if !switches(host).check {
            return "更新確認は無効です。".to_owned();
        }
        host.updates
            .status
            .clone()
            .unwrap_or_else(|| "GitHub を起動後と6時間ごとに確認します。".to_owned())
    })
}

/// Sets the status line and asks the panel to show it: a check started by
/// the timer or the command changes the line while no panel message is being
/// handled.
fn set_status(context: &Arc<Context>, text: &str) {
    context
        .state
        .with(|host| host.updates.status = Some(text.to_owned()));
    context.log.info(text);
    panel::refresh(context);
}

/// Starts the timer thread. Must not block.
pub fn start(context: &Arc<Context>) {
    let context = Arc::clone(context);
    let _ = thread::Builder::new()
        .name("adl-updates-timer".into())
        .spawn(move || {
            let mut delay = START_DELAY;
            while !context.stopping.wait(delay) {
                queue_automatic(&context);
                delay = PERIOD;
            }
        });
}

/// Queues one automatic check unless one is already waiting.
fn queue_automatic(context: &Arc<Context>) {
    if context
        .state
        .with(|host| std::mem::replace(&mut host.updates.auto_queued, true))
    {
        return;
    }
    let job = Arc::clone(context);
    context.lanes.spawn(Lane::Updates, move || {
        job.state.with(|host| host.updates.auto_queued = false);
        let _ = check(&job, false, &Cancel::new());
    });
}

/// A change of either setting ends the run in progress; the run would also
/// notice at its next stage, this makes a download stop at once.
pub fn host_changed(context: &Arc<Context>, change: &HostChange) {
    let affected = change.cause == Cause::Config
        && (change.keys.is_empty()
            || change
                .keys
                .iter()
                .any(|key| key == "checkForUpdates" || key == "autoUpdate"));
    if affected {
        cancel_current(context);
    }
}

fn cancel_current(context: &Arc<Context>) {
    let run = context.state.with(|host| {
        host.updates.status = None;
        host.updates.run.as_ref().map(|(_, run)| run.clone())
    });
    if let Some(run) = run {
        run.cancel();
    }
    panel::refresh(context);
}

/// `agentdesklink.checkForUpdates` (`manual` is true) and the timer
/// (`manual` is false), on `Lane::Updates`. Failures are reported through the
/// status line and the log, never as an error of the command.
pub fn check(context: &Arc<Context>, manual: bool, cancel: &Cancel) -> Result<(), RpcError> {
    if context.stopping.is_cancelled() {
        return Ok(());
    }
    let run = Cancel::new();
    let (id, settings, installed) = context.state.with(|host| {
        host.updates.runs += 1;
        let id = host.updates.runs;
        host.updates.run = Some((id, run.clone()));
        (id, switches(host), host.updates.installed.is_some())
    });
    // The request's own cancellation ends the run too.
    let _request = {
        let run = run.clone();
        cancel.subscribe(move || {
            run.cancel();
        })
    };
    if settings.check && !installed {
        execute(context, manual, settings, &run);
    }
    context.state.with(|host| {
        if host.updates.run.as_ref().is_some_and(|(other, _)| *other == id) {
            host.updates.run = None;
        }
    });
    Ok(())
}

fn execute(context: &Arc<Context>, manual: bool, settings: Switches, run: &Cancel) {
    let flag = Arc::new(AtomicBool::new(false));
    let _stop = {
        let flag = Arc::clone(&flag);
        run.subscribe(move || flag.store(true, std::sync::atomic::Ordering::Release))
    };
    let active = || {
        !run.is_cancelled()
            && !context.stopping.is_cancelled()
            && context.state.with(|host| switches(host)) == settings
    };
    let transport = transport(context);
    let fail = |error: &str| {
        if !active() {
            return;
        }
        set_status(context, FAILED);
        context.log.info(format!("update failed: {error}"));
        if manual {
            context.toast(Level::Warning, FAILED);
        }
    };

    set_status(context, "更新を確認しています…");
    // Staged rollout applies to automatic checks only: a person pressing the
    // check button gets the newest release at once.
    let rollout = (!manual).then_some(context.init.machine_id.as_str());
    let update = match update_host::discover(&*transport, rollout, &flag) {
        Ok(update) => update,
        Err(error) => return fail(&error),
    };
    if !active() {
        return;
    }
    let Some(update) = update else {
        return set_status(context, "この OS・CPU に対応する更新はありません。");
    };
    if !newer(&update.version, &context.init.extension_version) {
        return set_status(
            context,
            &format!("最新のバージョンです（v{}）。", context.init.extension_version),
        );
    }
    if !settings.auto {
        return announce(context, &update, manual);
    }
    set_status(
        context,
        &format!("v{} をダウンロードしています…", update.version),
    );
    let staged = match update_host::stage(&*transport, &update, &flag) {
        Ok(staged) => staged,
        Err(error) => return fail(&error),
    };
    if !active() {
        return;
    }
    let installation = match staged.file.to_str() {
        Some(path) => context.vscode.host_run(&HostAction::InstallVsix {
            path: path.to_owned(),
        }),
        None => Err(RpcError::internal()),
    };
    // The file is released as soon as VS Code is done with it, before any
    // prompt: a prompt can stay open for as long as the user likes.
    drop(staged);
    if let Err(error) = installation {
        return fail(&format!("{error:?}"));
    }
    context
        .state
        .with(|host| host.updates.installed = Some(update.version.clone()));
    set_status(
        context,
        &format!("v{} に更新しました。再読み込みすると反映されます。", update.version),
    );
    if !context.stopping.is_cancelled() {
        offer_reload(context, &update.version);
    }
}

fn newer(latest: &str, current: &str) -> bool {
    core::call(
        Operation::UpdateIsNewer,
        &json!({"latest": latest, "current": current}),
    )
    .is_ok_and(|value| value == true)
}

fn announce(context: &Arc<Context>, update: &Candidate, manual: bool) {
    set_status(
        context,
        &format!("v{} が利用可能です。自動更新は無効です。", update.version),
    );
    let first = context.state.with(|host| {
        let first = host.updates.last_notified.as_deref() != Some(&update.version);
        host.updates.last_notified = Some(update.version.clone());
        first
    });
    if manual || first {
        context.toast(
            Level::Info,
            format!(
                "AgentDeskLink v{} が利用可能です。自動更新を有効にするとインストールできます。",
                update.version
            ),
        );
    }
}

/// Shows the reload prompt on its own thread, so the check ends and the
/// staged file is already gone while the prompt waits.
fn offer_reload(context: &Arc<Context>, version: &str) {
    let context = Arc::clone(context);
    let mut message = UiMessage::new(
        Level::Info,
        format!("AgentDeskLink v{version} に更新しました。"),
    );
    message.items.push(UiItem {
        id: "reload".into(),
        title: RELOAD.into(),
        close: false,
    });
    let _ = thread::Builder::new()
        .name("adl-update-prompt".into())
        .spawn(move || {
            let failed = match context.vscode.ui_message(&message, &context.stopping) {
                Ok(Some(id)) if id == "reload" && !context.stopping.is_cancelled() => context
                    .vscode
                    .host_run(&HostAction::ReloadWindow)
                    .is_err(),
                Ok(_) => false,
                Err(_) => true,
            };
            if failed && !context.stopping.is_cancelled() {
                context.log.info("再読み込みの案内または実行に失敗しました。");
            }
        });
}

/// Cancels a running check and releases a staged file (it is owned by the
/// running check and deleted when that check unwinds).
pub fn shutdown(context: &Arc<Context>) {
    cancel_current(context);
}

#[cfg(test)]
mod tests;
