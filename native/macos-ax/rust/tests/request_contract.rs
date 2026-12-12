#[path = "../src/request_contract.rs"]
mod request_contract;

use request_contract::{
    adl_mac_parse_cli, adl_mac_request_field_allowed, adl_mac_request_id_valid, adl_mac_request_op,
    CliArguments, CliMode, RequestOp,
};

fn operation(value: &str) -> RequestOp {
    unsafe { adl_mac_request_op(value.as_ptr().cast(), value.len()) }
}

fn allows(op: RequestOp, key: &str) -> bool {
    unsafe { adl_mac_request_field_allowed(op as u32, key.as_ptr().cast(), key.len()) }
}

fn parse(args: &[&str]) -> CliArguments {
    let mut bytes = Vec::new();
    for arg in args {
        bytes.extend_from_slice(arg.as_bytes());
        bytes.push(0);
    }
    unsafe { adl_mac_parse_cli(bytes.as_ptr().cast(), bytes.len()) }
}

#[test]
fn all_production_operation_field_sets_are_exact() {
    let operations: &[(RequestOp, &str, &[&str])] = &[
        (RequestOp::Application, "application", &["action"]),
        (RequestOp::Discover, "discover", &[]),
        (RequestOp::Open, "open", &["target_id", "mode"]),
        (
            RequestOp::Snapshot,
            "snapshot",
            &["target_id", "session_id"],
        ),
        (RequestOp::Close, "close", &["target_id", "session_id"]),
        (RequestOp::Capture, "capture", &["target_id", "session_id"]),
        (
            RequestOp::Gesture,
            "gesture",
            &[
                "target_id",
                "session_id",
                "expected_revision",
                "input_token",
                "surface_id",
                "kind",
                "points",
                "swipe_backend",
            ],
        ),
        (
            RequestOp::PrepareInput,
            "prepare_input",
            &[
                "target_id",
                "session_id",
                "input_token",
                "point",
                "action",
                "expected_target",
            ],
        ),
        (
            RequestOp::CommitInput,
            "commit_input",
            &["target_id", "session_id", "confirmation_id", "value"],
        ),
        (
            RequestOp::Act,
            "act",
            &[
                "target_id",
                "session_id",
                "expected_revision",
                "action",
                "element_id",
                "value",
                "checked",
                "direction",
                "approved",
            ],
        ),
        (RequestOp::CancelInput, "cancel_input", &[]),
    ];
    let all_fields: Vec<_> = operations
        .iter()
        .flat_map(|(_, _, fields)| fields.iter().copied())
        .chain(["unknown", "", "request_id\0", "op\0request_id", "ACTION"])
        .collect();
    for &(expected, name, relevant) in operations {
        let op = operation(name);
        assert_eq!(op, expected, "{name}");
        assert!(allows(op, "op") && allows(op, "request_id"));
        for &field in &all_fields {
            assert_eq!(
                allows(op, field),
                relevant.contains(&field),
                "{name}/{field:?}"
            );
        }
    }
    for invalid in ["", "DISCOVER", "cancel", "act\0", "capture\r", "snapshot "] {
        assert_eq!(operation(invalid), RequestOp::Invalid);
    }
    assert!(!allows(RequestOp::Invalid, "op"));
    assert!(!unsafe { adl_mac_request_field_allowed(u32::MAX, b"op".as_ptr().cast(), 2) });
    assert!(!adl_mac_request_id_valid(0));
    assert!(adl_mac_request_id_valid(1));
    assert!(adl_mac_request_id_valid(128));
    assert!(!adl_mac_request_id_valid(129));
}

#[test]
fn launch_bindings_reference_the_original_order_and_preserve_arbitrary_values() {
    let args = [
        "--visual-enabled",
        "--app-path",
        "/App 名/path with spaces",
        "--app-id",
        "",
        "--all-apps",
        "--controls-file",
        "--app-id",
        "--restrict-targets",
        "--interactive-config",
        "{}",
        "--allow-all",
        "--lifecycle-enabled",
    ];
    let config = parse(&args);
    assert_eq!(config.mode, CliMode::Start);
    assert_eq!(config.flags, 31);
    assert_eq!(config.app_id, 4);
    assert_eq!(config.app_path, 2);
    assert_eq!(config.controls_file, 7);
    assert_eq!(config.interactive_config, 10);
    assert_eq!(config.operation_mode, usize::MAX);
    let tier = parse(&[
        "--app-id",
        "synthetic",
        "--app-path",
        "--release-input",
        "--operation-mode",
        "ask",
    ]);
    assert_eq!(tier.mode, CliMode::Start);
    assert_eq!(tier.flags, 0);
    assert_eq!(tier.app_path, 3);
    assert_eq!(tier.operation_mode, 5);
    assert_eq!(parse(&["--release-input"]).mode, CliMode::EmergencyRelease);
}

#[test]
fn malformed_cli_never_starts_and_preserves_the_existing_global_flag_filter() {
    assert_eq!(
        parse(&[
            "--app-id",
            "--visual-enabled",
            "fixture",
            "--app-path",
            "/App"
        ])
        .mode,
        CliMode::Start
    );
    let mut ordinary = vec!["--app-id", "fixture", "--app-path", "/App"];
    let baseline = ordinary.clone();
    for suffix in [
        &["--app-id", "duplicate"][..],
        &["--app-path"][..],
        &["--other", "value"][..],
        &["--operation-mode", "other"][..],
        &["--operation-mode", ""][..],
        &["--operation-mode", "ask", "--controls-file", "file.json"][..],
        &["--operation-mode", "standard", "--allow-all"][..],
        &["--visual-enabled", "--visual-enabled"][..],
        &["--all-apps", "--all-apps"][..],
        &["--allow-all", "--allow-all"][..],
        &["--restrict-targets", "--restrict-targets"][..],
        &["--lifecycle-enabled", "--lifecycle-enabled"][..],
        &["--release-input"][..],
    ] {
        ordinary.extend_from_slice(suffix);
        assert_eq!(parse(&ordinary).mode, CliMode::Invalid, "{suffix:?}");
        ordinary.truncate(baseline.len());
    }
    assert_eq!(parse(&[]).mode, CliMode::Invalid);
    assert_eq!(parse(&["--app-path", "/App"]).mode, CliMode::Invalid);
    assert_eq!(parse(&["--app-id", "fixture"]).mode, CliMode::Invalid);
    assert_eq!(
        parse(&["--release-input", "--visual-enabled"]).mode,
        CliMode::Invalid
    );
    let malformed = b"--release-input";
    assert_eq!(
        unsafe { adl_mac_parse_cli(malformed.as_ptr().cast(), malformed.len()) }.mode,
        CliMode::Invalid
    );
    assert_eq!(
        unsafe { adl_mac_parse_cli(std::ptr::null(), malformed.len()) }.mode,
        CliMode::Invalid
    );
}
