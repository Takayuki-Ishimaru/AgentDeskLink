use std::slice;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RequestOp {
    Invalid = 0,
    Discover = 1,
    Open = 2,
    Snapshot = 3,
    Act = 4,
    Close = 5,
    Capture = 6,
    Gesture = 7,
    PrepareInput = 8,
    CommitInput = 9,
    Application = 10,
    CancelInput = 11,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ApplicationAction {
    Invalid = 0,
    Status = 1,
    Launch = 2,
    Quit = 3,
}

pub(crate) fn request_op(op: &[u8]) -> RequestOp {
    match op {
        b"discover" => RequestOp::Discover,
        b"open" => RequestOp::Open,
        b"snapshot" => RequestOp::Snapshot,
        b"act" => RequestOp::Act,
        b"close" => RequestOp::Close,
        b"capture" => RequestOp::Capture,
        b"gesture" => RequestOp::Gesture,
        b"prepare_input" => RequestOp::PrepareInput,
        b"commit_input" => RequestOp::CommitInput,
        b"application" => RequestOp::Application,
        b"cancel_input" => RequestOp::CancelInput,
        _ => RequestOp::Invalid,
    }
}

pub(crate) fn application_action(action: &[u8]) -> ApplicationAction {
    match action {
        b"status" => ApplicationAction::Status,
        b"launch" => ApplicationAction::Launch,
        b"quit" => ApplicationAction::Quit,
        _ => ApplicationAction::Invalid,
    }
}

pub(crate) fn request_field_allowed(version: u8, field: &[u8]) -> bool {
    if !matches!(version, 1 | 2) {
        return false;
    }
    matches!(
        field,
        b"op"
            | b"request_id"
            | b"target_id"
            | b"mode"
            | b"session_id"
            | b"element_id"
            | b"expected_revision"
            | b"action"
            | b"value"
            | b"checked"
            | b"direction"
            | b"approved"
    ) || (version == 2
        && matches!(
            field,
            b"input_token"
                | b"surface_id"
                | b"kind"
                | b"points"
                | b"swipe_backend"
                | b"point"
                | b"expected_target"
                | b"confirmation_id"
        ))
}

// Longer strings cannot match any protocol name, including the shared keys.
unsafe fn name_bytes<'a>(data: *const u8, length: usize) -> &'a [u8] {
    if data.is_null() || !(1..=32).contains(&length) {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data, length) }
    }
}

/// # Safety
/// Non-null `op` points to `length` readable bytes for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_request_op(op: *const u8, length: usize) -> RequestOp {
    request_op(unsafe { name_bytes(op, length) })
}

/// # Safety
/// Non-null `key` points to `length` readable bytes for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_request_field_allowed(
    version: u8,
    key: *const u8,
    length: usize,
) -> bool {
    request_field_allowed(version, unsafe { name_bytes(key, length) })
}

/// # Safety
/// Non-null `action` points to `length` readable bytes for the duration of the call.
#[no_mangle]
pub unsafe extern "C" fn adl_uia_application_action(
    action: *const u8,
    length: usize,
) -> ApplicationAction {
    application_action(unsafe { name_bytes(action, length) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_exact_operation_has_a_distinct_abi_discriminant() {
        for (index, name) in [
            "discover",
            "open",
            "snapshot",
            "act",
            "close",
            "capture",
            "gesture",
            "prepare_input",
            "commit_input",
            "application",
            "cancel_input",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(
                unsafe { adl_uia_request_op(name.as_ptr(), name.len()) } as usize,
                index + 1
            );
        }
        let oversized = "x".repeat(33);
        for name in ["", "Open", "open\0", "open ", "opené", oversized.as_str()] {
            assert_eq!(
                unsafe { adl_uia_request_op(name.as_ptr(), name.len()) },
                RequestOp::Invalid
            );
        }
    }

    #[test]
    fn request_fields_preserve_the_v1_and_v2_sets() {
        for field in [
            "op",
            "request_id",
            "target_id",
            "mode",
            "session_id",
            "element_id",
            "expected_revision",
            "action",
            "value",
            "checked",
            "direction",
            "approved",
        ] {
            assert!(request_field_allowed(1, field.as_bytes()));
            assert!(request_field_allowed(2, field.as_bytes()));
        }
        for field in [
            "input_token",
            "surface_id",
            "kind",
            "points",
            "swipe_backend",
            "point",
            "expected_target",
            "confirmation_id",
        ] {
            assert!(!request_field_allowed(1, field.as_bytes()));
            assert!(request_field_allowed(2, field.as_bytes()));
        }
        for field in [
            b"op\0".as_slice(),
            b"args",
            b"pid",
            b"path",
            b"",
            b"command",
        ] {
            assert!(!request_field_allowed(1, field));
            assert!(!request_field_allowed(2, field));
        }
        assert!(!request_field_allowed(0, b"op"));
        assert!(!request_field_allowed(3, b"op"));
    }

    #[test]
    fn lifecycle_actions_are_exact_and_null_ffi_input_is_refused() {
        for (index, name) in ["status", "launch", "quit"].iter().enumerate() {
            assert_eq!(
                unsafe { adl_uia_application_action(name.as_ptr(), name.len()) } as usize,
                index + 1
            );
        }
        assert_eq!(application_action(b"quit\0"), ApplicationAction::Invalid);
        assert_eq!(application_action(b"Quit"), ApplicationAction::Invalid);
        let null = std::ptr::null();
        assert!(!unsafe { adl_uia_request_field_allowed(2, null, 2) });
        assert_eq!(unsafe { adl_uia_request_op(null, 2) }, RequestOp::Invalid);
        assert_eq!(
            unsafe { adl_uia_application_action(null, 2) },
            ApplicationAction::Invalid
        );
    }
}
