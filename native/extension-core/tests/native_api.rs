//! The native Rust API of the extension core: every function ends in the implementation the
//! numbered `dispatch` uses. Ports `rust-core.test.cjs` "workspace host exceptions stop effects and
//! leave the same Rust instance usable" for what survives without the WASM ABI: the order of
//! the settings effects and the closure form of `workspace_config`.

use adl_extension_core::{
    GrantLedgers, Operation, WorkspaceEffect, WorkspaceKey, call, client_entry_owned, dispatch, host_target,
    read_workspace_settings, workspace_profiles,
};
use serde_json::{Value, json};

#[test]
fn every_operation_number_round_trips() {
    for code in 0..29 {
        assert_eq!(Operation::from_code(code).unwrap().code(), code);
    }
    assert_eq!(Operation::from_code(29), None);
}

#[test]
fn call_matches_dispatch_for_results_and_errors() {
    let reply = |operation: Operation, request: Value| -> Value {
        serde_json::from_slice(&dispatch(operation.code(), request.to_string().as_bytes())).unwrap()
    };
    assert_eq!(call(Operation::Host, &json!({"platform": "linux", "arch": "x64"})).unwrap(), json!("linux-x64"));
    assert_eq!(reply(Operation::Host, json!({"platform": "linux", "arch": "x64"})), json!({"result": "linux-x64"}));
    let error = call(Operation::Host, &json!({"platform": "freebsd", "arch": "x64"})).unwrap_err();
    assert_eq!(reply(Operation::Host, json!({"platform": "freebsd", "arch": "x64"}))["error"], error);
    assert_eq!(host_target("win32", "arm64").unwrap(), "win32-arm64");
    // Operations that need host callbacks have typed functions instead.
    for operation in [Operation::WorkspaceSettings, Operation::WorkspaceProfiles, Operation::ConfigRead, Operation::ConfigWrite] {
        assert!(call(operation, &json!({})).is_err());
    }
}

// rust-core.test.cjs: "workspace host exceptions stop effects and leave the same Rust instance usable"
// (the effect order; exceptions are plain closure unwinding now and the core keeps no state)
#[test]
fn settings_effects_arrive_in_the_protocol_order_and_the_core_stays_usable() {
    let mut effects = Vec::new();
    read_workspace_settings(false, |effect, key, _| {
        effects.push((effect, key));
        0
    });
    assert_eq!(
        effects[..5],
        [
            (WorkspaceEffect::Inspect, WorkspaceKey::OperationMode),
            (WorkspaceEffect::Inspect, WorkspaceKey::AllowAllOperations),
            (WorkspaceEffect::Inspect, WorkspaceKey::Enabled),
            (WorkspaceEffect::Default, WorkspaceKey::Enabled),
            (WorkspaceEffect::Get, WorkspaceKey::SyncClients),
        ]
    );
    assert_eq!(effects.iter().map(|(effect, _)| effect.code()).take(5).collect::<Vec<_>>(), [0, 0, 0, 3, 2]);
    // 23 settings are each resolved once (Get, Select or Default); the permission ones are
    // inspected first and the mode and allow-all keys are inspected up front.
    let resolved = effects.iter().filter(|(effect, _)| *effect != WorkspaceEffect::Inspect).count();
    assert_eq!(resolved, 23);
    // A closure that panics stops the read; the next read starts clean.
    let stopped = std::panic::catch_unwind(|| {
        read_workspace_settings(false, |effect, _, _| {
            if effect == WorkspaceEffect::Default {
                panic!("host failure");
            }
            0
        })
    });
    assert!(stopped.is_err());
    let mut again = 0;
    read_workspace_settings(true, |_, _, _| {
        again += 1;
        0
    });
    assert!(again > 5);
}

#[test]
fn an_explicit_setting_is_selected_in_its_scope_and_a_legacy_install_defaults_to_closed() {
    // Operation mode explicitly stored in the workspace scope (bits 2..3) with code 1.
    let mut selected = Vec::new();
    let mut defaults = Vec::new();
    read_workspace_settings(true, |effect, key, argument| {
        match (effect, key) {
            (WorkspaceEffect::Inspect, WorkspaceKey::OperationMode) => return 0b0100,
            (WorkspaceEffect::Select, _) => selected.push((key, argument)),
            (WorkspaceEffect::Default, _) => defaults.push((key, argument)),
            _ => {}
        }
        0
    });
    assert_eq!(selected, [(WorkspaceKey::OperationMode, 1)]);
    assert!(defaults.iter().any(|(key, value)| *key == WorkspaceKey::Enabled && *value == 0), "legacy: disabled by default");
}

#[test]
fn profiles_ask_the_historical_settings_in_order_and_stop_at_the_first_present_one() {
    let mut asked = Vec::new();
    let reply = workspace_profiles(&json!({}), |key| {
        asked.push(key);
        false
    })
    .unwrap();
    assert_eq!(reply["legacy"], false);
    assert_eq!(asked.len(), 21);
    assert_eq!(asked[..3], [WorkspaceKey::Enabled, WorkspaceKey::SyncClients, WorkspaceKey::OperationMode]);
    assert_eq!(reply["writes"], json!([{"scope": "global", "value": "fresh"}, {"scope": "workspace", "value": "fresh"}]));

    let mut asked = 0;
    let reply = workspace_profiles(&json!({}), |_| {
        asked += 1;
        asked == 2
    })
    .unwrap();
    assert_eq!(asked, 2, "the first stored setting ends the search");
    assert_eq!(reply["legacy"], true);
    assert_eq!(reply["writes"][1], json!({"scope": "workspace", "value": "legacy"}));

    // A profile already stored is not overwritten and is not asked about.
    let reply = workspace_profiles(&json!({"profileSet": true, "workspaceSet": true, "workspaceLegacy": true}), |_| false).unwrap();
    assert_eq!(reply, json!({"legacy": true, "writes": []}));
}

#[test]
fn grant_ledgers_are_owned_values_that_do_not_depend_on_the_calling_thread() {
    let handle = "00000000-0000-4000-8000-000000000001";
    let mut ledgers = GrantLedgers::new();
    assert_eq!(ledgers.apply(&json!({"handle": handle, "event": "open"})).unwrap(), Value::Null);
    let ledgers = std::thread::spawn(move || {
        assert!(ledgers.apply(&json!({"handle": handle, "event": "open"})).is_err(), "already open");
        ledgers
    })
    .join()
    .unwrap();
    let mut other = GrantLedgers::new();
    assert_eq!(other.apply(&json!({"handle": handle, "event": "open"})).unwrap(), Value::Null, "ledgers are independent");
    let mut ledgers = ledgers;
    assert_eq!(ledgers.apply(&json!({"handle": handle, "event": "close"})).unwrap(), Value::Null);
    assert!(ledgers.apply(&json!({"handle": handle, "event": "close"})).is_err());
}

#[test]
fn client_entry_ownership_compares_exact_command_and_args() {
    let args = vec!["--managed".to_owned(), "/x".to_owned()];
    assert!(client_entry_owned("/bin/a", &args, "/bin/a", &args));
    assert!(!client_entry_owned("/bin/a", &args, "/bin/b", &args));
    assert!(!client_entry_owned("/bin/a", &args, "/bin/a", &args[..1]));
}
