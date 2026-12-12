//! Typed entry to the pure rules in `adl_extension_core`.
//!
//! The crate's operations keep the numbers that `rust-core.ts` and
//! `panel-protocol.ts` used (0 to 28); here they have names, and a call takes
//! and returns `serde_json::Value` without the byte and envelope handling.
//! Modules add their own typed wrappers on top of [`call`] in their own files.
//! Only the operations the sidecar reaches this way are named; everything
//! else it calls as ordinary functions of the crate (`native_api`,
//! `read_config_file`, `write_config_file` and so on).

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Operation {
    /// `update::bucket`: the staged-rollout share of a machine (the sidecar
    /// reaches it through `update_host::discover`; the tests ask directly).
    #[cfg(test)]
    UpdateBucket = 8,
    /// `update::is_newer`: version comparison.
    UpdateIsNewer = 9,
    PanelCommand = 18,
    PanelView = 19,
    PanelDesktopWriteOrder = 20,
    PanelMarkup = 23,
    PanelPermission = 26,
}

/// Runs one operation. The error is the crate's own message, meant for the
/// log and for tests, not for the user.
pub fn call(operation: Operation, request: &Value) -> Result<Value, String> {
    let input = serde_json::to_vec(request).map_err(|_| "invalid request".to_owned())?;
    let output = adl_extension_core::dispatch(operation as u32, &input);
    let mut reply: Value =
        serde_json::from_slice(&output).map_err(|_| "invalid extension-core reply".to_owned())?;
    match reply.get_mut("error").map(Value::take) {
        Some(Value::String(error)) => Err(error),
        Some(_) => Err("invalid extension-core reply".to_owned()),
        None => Ok(reply
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_result_and_an_error_are_unwrapped() {
        assert_eq!(
            call(
                Operation::UpdateIsNewer,
                &json!({"latest": "0.2.0", "current": "0.1.12"})
            ),
            Ok(json!(true))
        );
        assert!(call(Operation::UpdateIsNewer, &json!({})).is_err());
    }
}
