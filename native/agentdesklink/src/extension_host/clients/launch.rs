//! P6. Where the launch of the managed runtime comes from.
//!
//! The registrations in the AI clients start the same runtime and
//! environment as the MCP server definition VS Code gets: the first definition
//! of `provider::provide` (command, environment, the first folder as working
//! directory), exactly as `getLaunch` of `extension.ts` took
//! `provideMcpServerDefinitions()[0]`. Entries of `env` that are not strings
//! are dropped.

use super::manager::Launch;
use crate::extension_host::{
    host::{Cancel, Context},
    provider,
};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};

/// The launch of the current MCP definition, or `None` when none is
/// published (disabled, untrusted, no folder, runtime not verified).
pub fn from_provider(context: &Arc<Context>, cancel: &Cancel) -> Result<Option<Launch>, String> {
    let seq = context.seq();
    let reply = provider::provide(context, seq, cancel).map_err(|error| error.message)?;
    let cwd = context.state.with(|host| {
        host.snapshot
            .folders
            .first()
            .map(|folder| PathBuf::from(&folder.fs_path))
    });
    let (Some(definition), Some(cwd)) = (reply["definitions"].get(0), cwd) else {
        return Ok(None);
    };
    let Some(command) = definition["command"].as_str().filter(|command| !command.is_empty()) else {
        return Ok(None);
    };
    let env = definition["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| match value {
            Value::String(text) => Some((key.clone(), text.clone())),
            _ => None,
        })
        .collect();
    Ok(Some(Launch {
        command: PathBuf::from(command),
        env,
        cwd,
    }))
}

/// Test seam (debug builds only). `ADL_CLIENTS_TEST_LAUNCH` names a JSON
/// file that replaces the MCP definition, so that `tests/
/// extension_host_clients.rs` can drive the clients module while the provider
/// is not involved:
///
/// ```json
/// {"env": {"K": "v"}, "cwd": "/abs/dir", "command": "/abs/exe", "hold": "/abs/file", "none": true}
/// ```
///
/// `command` defaults to this executable, `none` answers "nothing to launch",
/// and while the file named by `hold` exists the preparation waits (until the
/// run is cancelled), which is how a test keeps an enable "preparing". The
/// file is read at every launch, so a test can change the environment
/// between two syncs.
#[cfg(debug_assertions)]
pub fn test_launch(cancel: &Cancel) -> Option<Result<Option<Launch>, String>> {
    let file = std::env::var_os("ADL_CLIENTS_TEST_LAUNCH")?;
    let read = || -> Result<Value, String> {
        let bytes = std::fs::read(&file).map_err(|error| error.to_string())?;
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())
    };
    let spec = match read() {
        Ok(spec) => spec,
        Err(error) => return Some(Err(error)),
    };
    if let Some(hold) = spec["hold"].as_str() {
        while std::path::Path::new(hold).exists() {
            if cancel.wait(std::time::Duration::from_millis(10)) {
                return Some(Err("cancelled".to_owned()));
            }
        }
    }
    // The hold may have been released together with a change of the spec.
    let spec = read().unwrap_or(spec);
    if spec["none"] == true {
        return Some(Ok(None));
    }
    let command = spec["command"]
        .as_str()
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())?;
    let env = spec["env"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect();
    Some(Ok(Some(Launch {
        command,
        env,
        cwd: PathBuf::from(spec["cwd"].as_str()?),
    })))
}
