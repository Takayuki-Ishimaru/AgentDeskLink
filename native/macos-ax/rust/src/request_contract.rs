use std::ffi::c_char;
use std::slice;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum RequestOp {
    Invalid = 0,
    Application = 1,
    Discover = 2,
    Open = 3,
    Snapshot = 4,
    Close = 5,
    Capture = 6,
    Gesture = 7,
    PrepareInput = 8,
    CommitInput = 9,
    Act = 10,
    CancelInput = 11,
}

struct Operation {
    kind: RequestOp,
    label: &'static [u8],
    fields: &'static [&'static [u8]],
}

const SESSION_FIELDS: &[&[u8]] = &[b"target_id", b"session_id"];
const OPERATIONS: &[Operation] = &[
    Operation {
        kind: RequestOp::Application,
        label: b"application",
        fields: &[b"action"],
    },
    Operation {
        kind: RequestOp::Discover,
        label: b"discover",
        fields: &[],
    },
    Operation {
        kind: RequestOp::Open,
        label: b"open",
        fields: &[b"target_id", b"mode"],
    },
    Operation {
        kind: RequestOp::Snapshot,
        label: b"snapshot",
        fields: SESSION_FIELDS,
    },
    Operation {
        kind: RequestOp::Close,
        label: b"close",
        fields: SESSION_FIELDS,
    },
    Operation {
        kind: RequestOp::Capture,
        label: b"capture",
        fields: SESSION_FIELDS,
    },
    Operation {
        kind: RequestOp::Gesture,
        label: b"gesture",
        fields: &[
            b"target_id",
            b"session_id",
            b"expected_revision",
            b"input_token",
            b"surface_id",
            b"kind",
            b"points",
            b"swipe_backend",
        ],
    },
    Operation {
        kind: RequestOp::PrepareInput,
        label: b"prepare_input",
        fields: &[
            b"target_id",
            b"session_id",
            b"input_token",
            b"point",
            b"action",
            b"expected_target",
        ],
    },
    Operation {
        kind: RequestOp::CommitInput,
        label: b"commit_input",
        fields: &[b"target_id", b"session_id", b"confirmation_id", b"value"],
    },
    Operation {
        kind: RequestOp::Act,
        label: b"act",
        fields: &[
            b"target_id",
            b"session_id",
            b"expected_revision",
            b"action",
            b"element_id",
            b"value",
            b"checked",
            b"direction",
            b"approved",
        ],
    },
    Operation {
        kind: RequestOp::CancelInput,
        label: b"cancel_input",
        fields: &[],
    },
];

unsafe fn bytes<'a>(value: *const c_char, length: usize) -> Option<&'a [u8]> {
    if length == 0 {
        return Some(&[]);
    }
    if value.is_null() || length > isize::MAX as usize {
        return None;
    }
    // The caller retains the byte span throughout the synchronous FFI call.
    Some(unsafe { slice::from_raw_parts(value.cast(), length) })
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_request_op(op: *const c_char, length: usize) -> RequestOp {
    let Some(op) = (unsafe { bytes(op, length) }) else {
        return RequestOp::Invalid;
    };
    OPERATIONS
        .iter()
        .find(|operation| operation.label == op)
        .map_or(RequestOp::Invalid, |operation| operation.kind)
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_request_field_allowed(
    op: u32,
    field: *const c_char,
    length: usize,
) -> bool {
    let Some(operation) = OPERATIONS
        .iter()
        .find(|operation| operation.kind as u32 == op)
    else {
        return false;
    };
    let Some(field) = (unsafe { bytes(field, length) }) else {
        return false;
    };
    matches!(field, b"op" | b"request_id") || operation.fields.contains(&field)
}

#[no_mangle]
pub extern "C" fn adl_mac_request_id_valid(utf8_length: usize) -> bool {
    (1..=128).contains(&utf8_length)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(C)]
pub enum CliMode {
    Invalid = 0,
    Start = 1,
    EmergencyRelease = 2,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct CliArguments {
    pub mode: CliMode,
    pub flags: u32,
    pub app_id: usize,
    pub app_path: usize,
    pub controls_file: usize,
    pub interactive_config: usize,
    pub operation_mode: usize,
}

const INVALID_CLI: CliArguments = CliArguments {
    mode: CliMode::Invalid,
    flags: 0,
    app_id: usize::MAX,
    app_path: usize::MAX,
    controls_file: usize::MAX,
    interactive_config: usize::MAX,
    operation_mode: usize::MAX,
};
const ALLOW_ALL: u32 = 1 << 2;

fn parse_cli(arguments: &[u8]) -> CliArguments {
    let Some(arguments) = arguments.strip_suffix(&[0]) else {
        return INVALID_CLI;
    };
    if arguments == b"--release-input" {
        return CliArguments {
            mode: CliMode::EmergencyRelease,
            ..INVALID_CLI
        };
    }

    let mut fields = [usize::MAX; 5];
    let mut next_field: Option<usize> = None;
    let mut flags = 0;
    for (index, argument) in arguments.split(|&byte| byte == 0).enumerate() {
        // The legacy CLI filters global flags before pairing options with values.
        let flag = match argument {
            b"--visual-enabled" => 1 << 0,
            b"--lifecycle-enabled" => 1 << 1,
            b"--allow-all" => ALLOW_ALL,
            b"--restrict-targets" => 1 << 3,
            b"--all-apps" => 1 << 4,
            _ => 0,
        };
        if flag != 0 {
            if flags & flag != 0 {
                return INVALID_CLI;
            }
            flags |= flag;
            continue;
        }
        if let Some(field) = next_field.take() {
            if field == 4 && !matches!(argument, b"standard" | b"ask") {
                return INVALID_CLI;
            }
            fields[field] = index;
        } else {
            let field = match argument {
                b"--app-id" => 0,
                b"--app-path" => 1,
                b"--controls-file" => 2,
                b"--interactive-config" => 3,
                b"--operation-mode" => 4,
                _ => return INVALID_CLI,
            };
            if fields[field] != usize::MAX {
                return INVALID_CLI;
            }
            next_field = Some(field);
        }
    }
    let [app_id, app_path, controls_file, interactive_config, operation_mode] = fields;
    if next_field.is_some()
        || app_id == usize::MAX
        || app_path == usize::MAX
        || (operation_mode != usize::MAX && (flags & ALLOW_ALL != 0 || controls_file != usize::MAX))
    {
        return INVALID_CLI;
    }
    CliArguments {
        mode: CliMode::Start,
        flags,
        app_id,
        app_path,
        controls_file,
        interactive_config,
        operation_mode,
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_parse_cli(
    arguments: *const c_char,
    length: usize,
) -> CliArguments {
    unsafe { bytes(arguments, length) }.map_or(INVALID_CLI, parse_cli)
}
