//! P6. The two operation control files as this module needs them.
//!
//! `operations.json` is the emergency stop of the whole extension (written by
//! `eh/control.rs`, P3); here it is only read, for "may external clients be
//! enabled at all". `ai-clients-control.json` is private to the external
//! clients: the bulk enable or disable stops it first (`hold`), and an enable
//! resumes it only if nobody changed it since (`resume` with the epoch of the
//! hold). While it is stopped, no running managed runtime is allowed to work.
//!
//! Both are `{"epoch": "<uuid>", "stopped": bool}` files of at most 512
//! bytes, owner-only, written as compare-and-swap through
//! `adl_extension_core::write_operation_control`. This is the same format the
//! `--host-operation` helper reads and writes (`operation_host.rs`); it is
//! re-implemented here, narrowly, so that this module depends on no other
//! package's code.

use adl_extension_core::{
    read_operation_control, read_operation_control_snapshot, write_operation_control,
};
use serde::{Deserialize, Serialize};
use std::{path::Path, process, thread, time::Duration};
use uuid::Uuid;

const RETRIES: usize = 40;
const RETRY_PERIOD: Duration = Duration::from_millis(25);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct State {
    pub epoch: String,
    pub stopped: bool,
}

fn is_epoch(value: &str) -> bool {
    value.len() == 36
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || byte == b'-')
        && Uuid::parse_str(value).is_ok()
}

fn parse(bytes: &[u8]) -> Result<State, String> {
    serde_json::from_slice::<State>(bytes)
        .ok()
        .filter(|state| is_epoch(&state.epoch))
        .ok_or_else(|| "invalid operation control state".to_owned())
}

/// `Ok(None)` when the file does not exist.
pub fn read(path: &Path) -> Result<Option<State>, String> {
    read_operation_control(path)
        .map_err(str::to_owned)?
        .map(|(bytes, _)| parse(&bytes))
        .transpose()
}

/// Whether the emergency stop allows operations: a state exists and is not
/// stopped (`readControl()?.stopped === false`).
pub fn running(path: &Path) -> bool {
    read(path).ok().flatten().is_some_and(|state| !state.stopped)
}

/// `allowsExternal`: an absent file allows, a stopped or unreadable one does
/// not.
pub fn allows(path: &Path) -> bool {
    matches!(read(path), Ok(None) | Ok(Some(State { stopped: false, .. })))
}

fn conflict(error: &str) -> bool {
    matches!(
        error,
        "refusing: config is locked by another writer"
            | "refusing: config changed since it was read"
            | "refusing: config changed before replacement"
            // On Windows a lock file that its owner is deleting at this very
            // moment cannot be created yet (the name is still pending
            // deletion), which reads as a failure to create it.
            | "cannot create the config lock file"
    )
}

/// Replaces the state with a new epoch. `wanted` decides from the current
/// state (None when the file is absent or unreadable) whether to write at
/// all; a conflicting writer is retried.
fn update(
    path: &Path,
    stopped: bool,
    wanted: impl Fn(Option<&State>) -> bool,
) -> Result<Option<State>, String> {
    for attempt in 0..=RETRIES {
        let snapshot = read_operation_control_snapshot(path).map_err(str::to_owned)?;
        let current = snapshot.as_ref().and_then(|(raw, _)| parse(raw).ok());
        if !wanted(current.as_ref()) {
            return Ok(None);
        }
        let state = State {
            epoch: Uuid::new_v4().to_string(),
            stopped,
        };
        let bytes = serde_json::to_vec(&state).map_err(|_| "invalid operation control state".to_owned())?;
        match write_operation_control(
            path,
            snapshot.as_ref().map(|(raw, _)| raw.as_slice()),
            &bytes,
            snapshot.as_ref().map_or(0o600, |(_, mode)| *mode),
            process::id(),
        ) {
            Ok(()) => return Ok(Some(state)),
            Err(error) if conflict(error) && attempt < RETRIES => thread::sleep(RETRY_PERIOD),
            Err(error) => return Err(error.to_owned()),
        }
    }
    unreachable!("the last attempt returns")
}

/// Stops the external clients and returns the state that holds them.
pub fn hold(path: &Path) -> Result<State, String> {
    update(path, true, |_| true)?.ok_or_else(|| "native operation control did not update the state".to_owned())
}

/// Resumes the external clients, but only from exactly the stopped state
/// whose epoch is `epoch`. `false`: somebody else changed it since.
pub fn resume(path: &Path, epoch: &str) -> bool {
    if !is_epoch(epoch) {
        return false;
    }
    update(path, false, |current| {
        current.is_some_and(|state| state.stopped && state.epoch == epoch)
    })
    .is_ok_and(|state| state.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    // contract.test.cjs: external control hold and resume (the bulk-enable ordering).
    #[test]
    fn a_hold_is_resumed_only_by_its_own_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ai-clients-control.json");
        assert!(allows(&path), "an absent file allows");
        assert!(!running(&path), "an absent operations file does not run");
        let first = hold(&path).unwrap();
        assert!(first.stopped && !allows(&path));
        let second = hold(&path).unwrap();
        assert_ne!(first.epoch, second.epoch);
        assert!(!resume(&path, &first.epoch), "a newer hold cannot be resumed by an older one");
        assert!(!allows(&path));
        assert!(resume(&path, &second.epoch));
        assert!(allows(&path) && running(&path));
        assert!(!resume(&path, &second.epoch), "resume works once");
        assert!(!resume(&path, "not-an-epoch"));
    }

    #[test]
    fn an_unreadable_file_neither_allows_nor_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ai-clients-control.json");
        std::fs::write(&path, b"{").unwrap();
        assert!(!allows(&path) && !running(&path));
    }
}
