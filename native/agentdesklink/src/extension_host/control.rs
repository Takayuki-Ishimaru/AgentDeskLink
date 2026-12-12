//! P3. Operation control: emergency stop, resume and the control file.
//!
//! Replaces `operation-control.ts` by calling `crate::operation_host`
//! directly, and watches `operations.json` in the global storage directory
//! every 100 ms (another window may stop operations).
//!
//! Restart contract (design 2.2): `operations.json` is shared by every VS Code
//! window of the installation, so [`start`] creates it when it is missing and
//! otherwise leaves its epoch alone: opening a window must not restart the MCP
//! servers of the others. Only a sidecar that replaces one that ended
//! abnormally (`Init::restart`) writes a fresh epoch, which revokes the
//! servers of its predecessor; resume and emergency stop renew it as always.
//! A stop is never lifted. The approval token is per sidecar process.
//! Every epoch change calls `approval::revoke` and `provider::invalidate`.
//!
//! One thread (`adl-control`) does the start-up work in a fixed order and then
//! watches the file: it stores the default-value profile
//! (`settings::persist_profiles`, which waits for the shim), creates the file
//! if it is missing, renews the epoch, and marks the module started. Nothing
//! is published before that ([`wait_started`]).

use super::{
    approval, clients,
    host::{Cancel, Context, Revocation},
    panel, provider, settings,
    wire::RpcError,
};
use crate::operation_host::{self, OperationState};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::Duration,
};

const WATCH_INTERVAL: Duration = Duration::from_millis(100);

/// This module's part of `Host`.
#[derive(Default)]
pub struct State {
    /// The start-up work is done: the profile is stored and the epoch of
    /// this process is in the file (or writing it failed).
    started: bool,
    /// The state the modules were last told about. `None` while the file is
    /// missing, unreadable or locked by a stranded writer, which counts as
    /// stopped.
    last: Option<OperationState>,
    /// Held while this process writes the file and records what it wrote,
    /// and while the watcher reads the file and compares. Without it the
    /// watcher could see a write of this process before `last` says so and
    /// report it as a change made elsewhere, which would withdraw a
    /// definition that is being computed for the new state.
    io: Arc<Mutex<()>>,
}

/// `operations.json`: the emergency stop of every window of this installation.
pub fn control_path(context: &Context) -> PathBuf {
    Path::new(&context.init.global_storage_path).join("operations.json")
}

/// `ai-clients-control.json`: the hold on external AI clients.
pub fn external_control_path(context: &Context) -> PathBuf {
    Path::new(&context.init.global_storage_path).join("ai-clients-control.json")
}

/// The state in the file right now (`readControl`). `None` when it is
/// missing, invalid or being written.
pub fn read(context: &Context) -> Option<OperationState> {
    operation_host::read(&control_path(context)).ok().flatten()
}

/// The state this module last saw in the file, for a caller that holds the
/// state lock and must not read files (`policy::approval_facts`). At most
/// one watcher interval (100 ms) behind a change made by another window.
pub fn last_of(host: &super::host::Host) -> Option<&OperationState> {
    host.control.last.as_ref()
}

/// Whether operations are stopped (`operationsStopped`): anything but a
/// readable running state.
pub fn stopped(context: &Context) -> bool {
    read(context).is_none_or(|state| state.stopped)
}

/// Whether external AI clients may run (`externalAllowed`).
#[cfg(test)]
pub fn allows_external(context: &Context) -> bool {
    matches!(
        operation_host::read(&external_control_path(context)),
        Ok(state) if state.as_ref().is_none_or(|state| !state.stopped)
    )
}

/// Holds the external AI clients while settings are rewritten. `None` when
/// they were already stopped, so there is nothing to resume.
pub fn pause_external(context: &Context) -> Option<OperationState> {
    operation_host::pause(&external_control_path(context))
        .ok()
        .flatten()
}

/// Stops the external AI clients (the hold of `setAllClientsEnabled`).
#[cfg(test)]
pub fn stop_external(context: &Context) -> Result<OperationState, RpcError> {
    operation_host::stop(&external_control_path(context)).map_err(failed)
}

/// Lifts a hold if it is still the one `epoch` names.
pub fn resume_external(context: &Context, epoch: &str) -> bool {
    operation_host::resume_expected(&external_control_path(context), epoch).unwrap_or(false)
}

fn failed(error: &'static str) -> RpcError {
    RpcError::failed(format!(
        "操作制御ファイルを更新できません / Cannot update the operation control file: {error}"
    ))
}

/// Tells the other modules that the control state is now `state`
/// (`controlChanged`). Does nothing when they already know it.
fn poll(context: &Arc<Context>) {
    let io = context.state.with(|host| Arc::clone(&host.control.io));
    let new = {
        let _io = io.lock().unwrap_or_else(PoisonError::into_inner);
        let state = read(context);
        context.state.with(|host| {
            if host.control.last == state {
                return false;
            }
            host.control.last = state;
            true
        })
    };
    if new {
        approval::revoke(context, Revocation::EmergencyStop);
        provider::invalidate(context);
        clients::control_changed(context);
        panel::refresh(context);
    }
}

/// Runs a write of this process and records its outcome as known, so the
/// watcher does not report it again. After a failed write the file is read
/// to learn what it holds now.
fn write(
    context: &Context,
    action: impl FnOnce(&Path) -> Result<OperationState, &'static str>,
) -> Result<OperationState, &'static str> {
    let io = context.state.with(|host| Arc::clone(&host.control.io));
    let _io = io.lock().unwrap_or_else(PoisonError::into_inner);
    let result = action(&control_path(context));
    let seen = match &result {
        Ok(state) => Some(state.clone()),
        Err(_) => read(context),
    };
    context.state.with(|host| host.control.last = seen);
    result
}

/// Renews the epoch after a policy change (`revokePolicy`): running servers
/// stop being current, a stop stays a stop. The caller revokes approvals and
/// invalidates the definitions.
///
/// Before the start-up work is done this does nothing: no definition has been
/// published yet, the start-up renews the epoch anyway, and rotating a file
/// that does not exist yet would create it as stopped. An error after that
/// means the file could not be written; it then reads as stopped or keeps an
/// epoch for which no new definition is given.
pub fn rotate(context: &Arc<Context>) -> Result<Option<OperationState>, &'static str> {
    if !context.state.with(|host| host.control.started) {
        return Ok(None);
    }
    write(context, operation_host::rotate).map(Some)
}

fn startup(context: &Arc<Context>) {
    // Before the file exists: a later activation must not take this one for
    // an older version (see `settings::start`).
    settings::persist_profiles(context);
    // `rotate` alone would turn a missing file into a stop. Unless the
    // previous sidecar crashed, the epoch the file holds stays current.
    let restart = context.init.restart;
    if let Err(error) = write(context, |path| match operation_host::initialize(path)? {
        Some(state) if !restart => Ok(state),
        _ => operation_host::rotate(path),
    }) {
        context.log.warn(format!(
            "Native operation control could not be initialized: {error}"
        ));
    }
    // After a restart the servers of the earlier sidecar held the previous
    // epoch; nothing it handed out may stay valid. This is done
    // before the module counts as started, so that a computation which was
    // waiting for the start is not invalidated by it.
    approval::revoke(context, Revocation::Restart);
    provider::reset(context);
    context.state.with(|host| host.control.started = true);
    panel::refresh(context);
}

/// Renews the epoch and starts the watcher thread (which ends when
/// `Context::stopping` fires). Must not block.
pub fn start(context: &Arc<Context>) {
    let worker = Arc::clone(context);
    let spawned = thread::Builder::new()
        .name("adl-control".into())
        .spawn(move || {
            startup(&worker);
            while !worker.stopping.wait(WATCH_INTERVAL) {
                poll(&worker);
            }
        });
    if spawned.is_err() {
        // Without the thread nothing renews the epoch: publish nothing.
        context
            .log
            .error("Native operation control could not be started.");
    }
}

/// Waits until the start-up work is done. False when `cancel` or
/// `Context::stopping` fired first.
pub fn wait_started(context: &Arc<Context>, cancel: &Cancel) -> bool {
    loop {
        if context.state.with(|host| host.control.started) {
            return true;
        }
        if context.stopping.is_cancelled() || cancel.wait(Duration::from_millis(5)) {
            return false;
        }
    }
}

/// `agentdesklink.emergencyStop`, on `Lane::Control`. Works in untrusted and
/// empty windows.
pub fn emergency_stop(context: &Arc<Context>, _cancel: &Cancel) -> Result<(), RpcError> {
    write(context, operation_host::stop).map_err(failed)?;
    approval::revoke(context, Revocation::EmergencyStop);
    provider::invalidate(context);
    clients::control_changed(context);
    panel::refresh(context);
    context
        .log
        .info("Emergency stop requested: all extension-managed servers revoked.");
    Ok(())
}

/// `agentdesklink.resumeOperations`, on `Lane::Control`.
pub fn resume(context: &Arc<Context>, _cancel: &Cancel) -> Result<(), RpcError> {
    write(context, operation_host::resume).map_err(failed)?;
    approval::revoke(context, Revocation::EmergencyStop);
    provider::invalidate(context);
    clients::control_changed(context);
    panel::refresh(context);
    Ok(())
}

/// Stops the watcher. Runs on the reader thread. The watcher is timed by
/// `Context::stopping`, which the router has already fired.
pub fn shutdown(_context: &Arc<Context>) {}

/// Does the start-up work on the calling thread, without the watcher.
#[cfg(test)]
pub fn start_for_test(context: &Arc<Context>) {
    startup(context);
}

/// One pass of the watcher.
#[cfg(test)]
pub fn poll_for_test(context: &Arc<Context>) {
    poll(context);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::{
        host::StateScope,
        testing::{Call, FakeVsCode},
    };
    use serde_json::Value;
    use std::fs;

    fn harness() -> (Arc<FakeVsCode>, Arc<Context>, tempfile::TempDir) {
        let fake = FakeVsCode::new();
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().canonicalize().unwrap();
        let context = fake.context_with(|init| {
            init.global_storage_path = path.to_string_lossy().into_owned();
        });
        provider::start(&context);
        (fake, context, storage)
    }

    fn file(context: &Context) -> Value {
        serde_json::from_slice(&fs::read(control_path(context)).unwrap()).unwrap()
    }

    fn changes(fake: &FakeVsCode) -> usize {
        fake.take_calls()
            .iter()
            .filter(|call| matches!(call, Call::McpChanged))
            .count()
    }

    // Replaces contract.test.cjs: "the native extension uses Rust control
    // files for activation, stop, restart, and pending permission changes"
    // (activation, stop and resume; the watcher is below).
    #[test]
    fn start_creates_a_running_state_and_stop_and_resume_change_the_epoch() {
        let (fake, context, _storage) = harness();
        assert!(stopped(&context), "no file reads as stopped");
        start_for_test(&context);
        assert!(wait_started(&context, &Cancel::new()));
        let first = read(&context).unwrap();
        assert!(!first.stopped);
        assert_eq!(
            file(&context),
            serde_json::json!({"epoch": first.epoch, "stopped": false})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(control_path(&context))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(changes(&fake), 0, "nothing was published before the start");

        emergency_stop(&context, &Cancel::new()).unwrap();
        let halted = read(&context).unwrap();
        assert!(halted.stopped && stopped(&context));
        assert_ne!(halted.epoch, first.epoch);
        assert!(
            fake.logs()
                .iter()
                .any(|line| line.contains("Emergency stop requested"))
        );
        assert!(changes(&fake) > 0, "the definitions are withdrawn");

        resume(&context, &Cancel::new()).unwrap();
        let resumed = read(&context).unwrap();
        assert!(!resumed.stopped);
        assert_ne!(resumed.epoch, halted.epoch);
        assert_ne!(resumed.epoch, first.epoch);
        assert!(changes(&fake) > 0);
        assert!(
            !control_path(&context)
                .with_extension("json.agentdesklink.lock")
                .exists()
        );
    }

    // The restart contract of docs/EXTENSION_HOST_PROTOCOL.md section 9: the
    // control file is shared by every window, so a start leaves its epoch
    // alone, a restart after a crash renews it, and a stop is never lifted.
    #[test]
    fn only_a_restart_renews_the_epoch_and_a_stop_is_kept() {
        let (fake, context, storage) = harness();
        start_for_test(&context);
        let first = read(&context).unwrap();
        let path = storage.path().canonicalize().unwrap();
        let next = |restart: bool| {
            let path = path.to_string_lossy().into_owned();
            fake.context_with(move |init| {
                init.global_storage_path = path;
                init.restart = restart;
            })
        };
        // Another window opens.
        start_for_test(&next(false));
        assert_eq!(read(&context).unwrap(), first, "a plain start keeps the epoch");
        // The sidecar of this window crashed and was started again.
        start_for_test(&next(true));
        let second = read(&context).unwrap();
        assert_ne!(first.epoch, second.epoch);
        assert!(!second.stopped);
        emergency_stop(&context, &Cancel::new()).unwrap();
        let halted = read(&context).unwrap();
        start_for_test(&next(false));
        assert_eq!(read(&context).unwrap(), halted);
        start_for_test(&next(true));
        let restarted = read(&context).unwrap();
        assert!(restarted.stopped, "a restart never lifts an emergency stop");
        assert_ne!(restarted.epoch, halted.epoch);
    }


    // Replaces contract.test.cjs: "an operation-control file written by this
    // version does not reclassify a fresh profile" (the order of the two
    // writes): the profile is stored before the control file exists.
    #[test]
    fn the_profile_is_stored_before_the_control_file_is_created() {
        let (fake, context, _storage) = harness();
        settings::start(&context);
        assert!(!control_path(&context).exists());
        start_for_test(&context);
        assert_eq!(
            fake.memento(StateScope::Global, settings::DEFAULTS_STATE),
            Some(serde_json::json!("fresh"))
        );
        assert!(control_path(&context).exists());
        // The wire test `a_fresh_installation_gets_the_fresh_defaults_and_keeps_them`
        // checks that the file is absent while each write is pending.
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| matches!(call, Call::StateUpdate { .. }))
                .count(),
            2
        );
    }

    // Replaces contract.test.cjs: "the native extension uses Rust control
    // files ..." (the watcher: a stranded lock file reads as stopped and
    // refreshes the provider; removing it restores the same epoch) and "stop
    // stays available in untrusted and empty windows ..." (the control part).
    #[test]
    fn the_watcher_reports_changes_made_elsewhere_once() {
        let (fake, context, _storage) = harness();
        fake.set_trusted(false);
        fake.set_folders(&[]);
        start_for_test(&context);
        let running = read(&context).unwrap();
        changes(&fake);
        poll_for_test(&context);
        assert_eq!(changes(&fake), 0, "nothing changed");

        // Another window stops operations.
        let other = operation_host::stop(&control_path(&context)).unwrap();
        poll_for_test(&context);
        assert_eq!(changes(&fake), 1);
        poll_for_test(&context);
        assert_eq!(changes(&fake), 0);
        assert!(stopped(&context));
        assert_ne!(other.epoch, running.epoch);

        resume(&context, &Cancel::new()).unwrap();
        let resumed = read(&context).unwrap();
        changes(&fake);
        let lock = PathBuf::from(format!(
            "{}.agentdesklink.lock",
            control_path(&context).display()
        ));
        fs::write(&lock, "stranded operation lock").unwrap();
        poll_for_test(&context);
        assert_eq!(changes(&fake), 1);
        assert!(stopped(&context), "an incomplete write reads as stopped");
        fs::remove_file(&lock).unwrap();
        poll_for_test(&context);
        assert_eq!(changes(&fake), 1);
        assert_eq!(read(&context), Some(resumed));
    }

    // Replaces contract.test.cjs: "the native extension uses Rust control
    // files ..." (the external hold: a stop from another window survives a
    // pause and resume of this one).
    #[test]
    fn an_external_hold_resumes_only_its_own_pause() {
        let (_fake, context, _storage) = harness();
        assert!(allows_external(&context), "no file means no hold");
        let hold = pause_external(&context).unwrap();
        assert!(!allows_external(&context));
        assert!(resume_external(&context, &hold.epoch));
        assert!(allows_external(&context));

        let other = operation_host::stop(&external_control_path(&context)).unwrap();
        assert_eq!(pause_external(&context), None, "already stopped elsewhere");
        let preserved = operation_host::read(&external_control_path(&context))
            .unwrap()
            .unwrap();
        assert!(preserved.stopped);
        assert_ne!(preserved.epoch, other.epoch);
        assert!(!resume_external(&context, &hold.epoch));
        assert!(!resume_external(&context, "not an epoch"));
        assert!(!allows_external(&context));

        // A stop that lands while this window holds a pause wins.
        operation_host::resume(&external_control_path(&context)).unwrap();
        let hold = pause_external(&context).unwrap();
        let latest = stop_external(&context).unwrap();
        assert!(!resume_external(&context, &hold.epoch));
        assert_eq!(
            operation_host::read(&external_control_path(&context)).unwrap(),
            Some(latest)
        );
    }

    #[test]
    fn rotation_keeps_the_stop_flag_and_is_not_reported_twice() {
        let (fake, context, _storage) = harness();
        start_for_test(&context);
        let before = read(&context).unwrap();
        changes(&fake);
        let rotated = rotate(&context).unwrap().unwrap();
        assert!(!rotated.stopped);
        assert_ne!(rotated.epoch, before.epoch);
        // The caller announces the change; the watcher has nothing to add.
        poll_for_test(&context);
        assert_eq!(changes(&fake), 0);
        emergency_stop(&context, &Cancel::new()).unwrap();
        assert!(rotate(&context).unwrap().unwrap().stopped);
    }

    // A change that arrives before the start-up work is done must not create
    // the file as stopped.
    #[test]
    fn rotation_before_the_start_up_leaves_the_file_alone() {
        let (_fake, context, _storage) = harness();
        assert_eq!(rotate(&context), Ok(None));
        assert!(!control_path(&context).exists());
        start_for_test(&context);
        assert!(!stopped(&context));
    }
}
