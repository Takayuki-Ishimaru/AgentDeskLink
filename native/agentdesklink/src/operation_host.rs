use adl_extension_core::{
    read_operation_control, read_operation_control_snapshot, write_operation_control,
};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    thread,
    time::Duration,
};
use uuid::Uuid;

const INVALID_STATE: &str = "invalid operation control state";
const INVALID_REQUEST: &str = "invalid operation control request";
const RETRIES: usize = 40;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct OperationState {
    pub epoch: String,
    pub stopped: bool,
}

impl OperationState {
    fn parse(bytes: &[u8]) -> Result<Self, &'static str> {
        let state: Self = serde_json::from_slice(bytes).map_err(|_| INVALID_STATE)?;
        if !is_epoch(&state.epoch) {
            return Err(INVALID_STATE);
        }
        Ok(state)
    }
}

pub fn is_epoch(value: &str) -> bool {
    value.len() == 36
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || byte == b'-')
        && Uuid::parse_str(value).is_ok()
}

pub fn read(path: &Path) -> Result<Option<OperationState>, &'static str> {
    read_operation_control(path)?
        .map(|(bytes, _)| OperationState::parse(&bytes))
        .transpose()
}

#[derive(Clone, Copy)]
enum Change<'a> {
    Initialize,
    Stop,
    Resume(Option<&'a str>),
    Rotate,
    Pause,
}

fn update(path: &Path, change: Change<'_>) -> Result<Option<OperationState>, &'static str> {
    for attempt in 0..=RETRIES {
        let snapshot = read_operation_control_snapshot(path)?;
        if matches!(change, Change::Initialize) && snapshot.is_some() {
            match read(path) {
                Err(
                    "operation control has an incomplete write"
                    | "operation control changed while being read",
                ) if attempt < RETRIES => {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
                state => return state,
            }
        }
        let current = snapshot
            .as_ref()
            .map(|(raw, _)| OperationState::parse(raw))
            .transpose();
        let (stopped, report_epoch) = match change {
            Change::Initialize => (false, true),
            Change::Stop => (true, true),
            Change::Rotate => (
                current.ok().flatten().is_none_or(|state| state.stopped),
                true,
            ),
            // Change the epoch even if already stopped, invalidating any prior
            // temporary pause that might otherwise reopen this state.
            Change::Pause => (true, current?.is_none_or(|state| !state.stopped)),
            Change::Resume(Some(expected)) => {
                if !current.is_ok_and(|state| {
                    state.is_some_and(|state| state.stopped && state.epoch == expected)
                }) {
                    return Ok(None);
                }
                (false, true)
            }
            Change::Resume(None) => {
                current?;
                (false, true)
            }
        };
        let state = OperationState {
            epoch: Uuid::new_v4().to_string(),
            stopped,
        };
        let bytes = serde_json::to_vec(&state).map_err(|_| INVALID_STATE)?;
        match write_operation_control(
            path,
            snapshot.as_ref().map(|(raw, _)| raw.as_slice()),
            &bytes,
            snapshot.as_ref().map_or(0o600, |(_, mode)| *mode),
            std::process::id(),
        ) {
            Ok(()) => return Ok(report_epoch.then_some(state)),
            Err(error) if is_write_conflict(error) => match change {
                Change::Resume(Some(_)) => return Ok(None),
                Change::Resume(None) => return Err(error),
                _ if attempt < RETRIES => thread::sleep(Duration::from_millis(25)),
                _ => return Err(error),
            },
            Err(error) => return Err(error),
        }
    }
    unreachable!("every terminal attempt returns")
}

// The extension host (`extension_host::control`) calls these directly. No
// other process changes the file through this code.

/// Creates the control file (running, fresh epoch) when it is missing and
/// returns the stored state. An existing file is left as it is.
pub fn initialize(path: &Path) -> Result<Option<OperationState>, &'static str> {
    update(path, Change::Initialize)
}

/// Emergency stop: stopped, with a fresh epoch.
pub fn stop(path: &Path) -> Result<OperationState, &'static str> {
    changed(update(path, Change::Stop))
}

/// Unconditional resume: running, with a fresh epoch.
pub fn resume(path: &Path) -> Result<OperationState, &'static str> {
    changed(update(path, Change::Resume(None)))
}

/// Resumes only while the file still holds the pause that `expected` names.
/// `Ok(false)` when another writer changed it in the meantime.
pub fn resume_expected(path: &Path, expected: &str) -> Result<bool, &'static str> {
    if !is_epoch(expected) {
        return Err(INVALID_REQUEST);
    }
    update(path, Change::Resume(Some(expected))).map(|state| state.is_some())
}

/// A fresh epoch that keeps the stopped flag. A missing or unreadable file
/// becomes stopped.
pub fn rotate(path: &Path) -> Result<OperationState, &'static str> {
    changed(update(path, Change::Rotate))
}

/// A temporary stop. `None` when the file was already stopped: its epoch
/// still changes, but there is nothing for the caller to resume.
pub fn pause(path: &Path) -> Result<Option<OperationState>, &'static str> {
    update(path, Change::Pause)
}

fn changed(
    result: Result<Option<OperationState>, &'static str>,
) -> Result<OperationState, &'static str> {
    result?.ok_or("native operation control did not update the state")
}

fn is_write_conflict(error: &str) -> bool {
    matches!(
        error,
        "refusing: config is locked by another writer"
            | "refusing: config changed since it was read"
            | "refusing: config changed before replacement"
    )
}

#[cfg(test)]
mod tests;
