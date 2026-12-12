//! Wire contract of `agentdesklink --host-extension`
//! (`docs/EXTENSION_HOST_PROTOCOL.md`), exercised on the real binary.
//!
//! The feature modules are still skeletons, so the tests reach the sidecar's
//! concurrency through `$/probe` (enabled per process by an environment
//! variable): sleep until cancelled, call the shim, flood the send queue.

#[path = "support/vscode_peer.rs"]
mod vscode_peer;

use serde_json::{Value, json};
use std::{
    io::Write,
    process::Command,
    sync::mpsc::channel,
    thread,
    time::{Duration, Instant},
};
use vscode_peer::{EXIT_DEADLINE, MAX_LINE_BYTES, Message, Options, VsCodePeer, WAIT};

fn probing() -> Options {
    Options {
        probe: true,
        ..Options::default()
    }
}

fn manual() -> Options {
    Options {
        probe: true,
        auto: false,
        ..Options::default()
    }
}

fn code(result: &Result<Value, Value>) -> &str {
    match result {
        Ok(_) => "",
        Err(error) => error["code"].as_str().unwrap(),
    }
}

fn state(peer: &mut VsCodePeer) -> Value {
    peer.probe(json!({"op": "state"}))
        .expect("the sidecar still answers")
}

#[test]
fn approval_probe_waits_for_startup_and_can_be_cancelled() {
    let mut options = manual();
    options.shim.global_state.clear();
    let mut peer = VsCodePeer::start(options);
    let (persist, params) = peer.expect_request("state.update");
    assert_eq!(params["scope"], "global");
    assert_eq!(params["key"], "agentdesklink.permissionDefaults.v011");

    // Hold the profile write so startup cannot finish and revoke a new credential.
    let publish = json!({
        "op": "approval",
        "do": "publish",
        "epoch": "99999999-9999-4999-8999-999999999999"
    });
    let cancelled = peer.request("$/probe", publish.clone());
    let deadline = Instant::now() + Duration::from_millis(200);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Some(message) = peer.next(left) else {
            break;
        };
        assert!(
            !matches!(message, Message::Response { id, .. } if id == cancelled),
            "test credentials were published before startup finished"
        );
    }
    assert_eq!(state(&mut peer)["trusted"], true);
    peer.cancel(cancelled);
    assert_eq!(code(&peer.response(cancelled)), "cancelled");

    let pending = peer.request("$/probe", publish);
    peer.respond(persist, Value::Null);
    let credentials = peer.response(pending).expect("the approval probe answers");
    assert!(
        credentials["url"]
            .as_str()
            .is_some_and(|url| url.starts_with("http://127.0.0.1:"))
    );
}

/// The sidecar must end with failure and say why on standard error.
fn fails(peer: &mut VsCodePeer, reason: &str) {
    assert_eq!(peer.exit_code(WAIT), 1, "stderr: {}", peer.stderr());
    let stderr = peer.stderr();
    assert!(stderr.contains(reason), "{stderr:?} lacks {reason:?}");
}

// --- version ---------------------------------------------------------------

#[test]
fn initialize_reports_the_protocol_the_runtime_version_and_the_target() {
    let mut peer = VsCodePeer::spawn(Options {
        restart: true,
        ..probing()
    });
    let result = peer.call("initialize", peer.initialize_params()).unwrap();
    assert_eq!(result["protocol"], 1);
    assert_eq!(result["version"], env!("CARGO_PKG_VERSION"));
    let target = result["target"].as_str().unwrap();
    assert!(
        [
            "win32-x64",
            "linux-x64",
            "darwin-arm64",
            "darwin-x64",
            "linux-arm64",
            "win32-arm64"
        ]
        .contains(&target),
        "{target}"
    );
    assert!(result["runtime"]["state"].is_string());
    let state = state(&mut peer);
    assert_eq!(state["seq"], 1);
    assert_eq!(state["trusted"], true);
    assert_eq!(state["folders"], 1);
    assert_eq!(state["restart"], true);
    // A second initialize is refused and changes nothing.
    let again = peer.call("initialize", peer.initialize_params());
    assert_eq!(code(&again), "rejected");
}

#[test]
fn any_protocol_other_than_the_exact_version_is_answered_and_ends_the_sidecar() {
    for protocol in [
        json!(0),
        json!(2),
        json!("1"),
        json!(1.5),
        json!(-1),
        Value::Null,
    ] {
        let mut peer = VsCodePeer::spawn(Options::default());
        let mut params = peer.initialize_params();
        params["protocol"] = protocol.clone();
        let result = peer.call("initialize", params);
        assert_eq!(code(&result), "protocol_mismatch", "{protocol}");
        fails(&mut peer, "protocol version mismatch");
    }
    // A missing member is the same as a wrong one.
    let mut peer = VsCodePeer::spawn(Options::default());
    let mut params = peer.initialize_params();
    params.as_object_mut().unwrap().remove("protocol");
    assert_eq!(code(&peer.call("initialize", params)), "protocol_mismatch");
    fails(&mut peer, "protocol version mismatch");
}

#[test]
fn the_first_message_must_be_a_valid_initialize_request() {
    let mut peer = VsCodePeer::spawn(Options::default());
    peer.notify("host.changed", json!({}));
    fails(&mut peer, "did not start with initialize");

    let mut peer = VsCodePeer::spawn(Options::default());
    peer.request("mcp.provide", json!({"seq": 1}));
    fails(&mut peer, "did not start with initialize");

    let mut peer = VsCodePeer::spawn(Options::default());
    let mut params = peer.initialize_params();
    params.as_object_mut().unwrap().remove("snapshot");
    assert_eq!(code(&peer.call("initialize", params)), "invalid_params");
    fails(&mut peer, "invalid extension host initialize request");

    let mut peer = VsCodePeer::spawn(Options::default());
    peer.send_bytes(b"hello\n").unwrap();
    fails(&mut peer, "malformed extension host message");
}

// --- limits and malformed input --------------------------------------------

fn padded_notification(length: usize) -> Vec<u8> {
    let frame = br#"{"method":"test.ignored","params":""}"#.len();
    let mut line = br#"{"method":"test.ignored","params":""#.to_vec();
    line.resize(line.len() + length - frame, b'a');
    line.extend_from_slice(b"\"}");
    assert_eq!(line.len(), length);
    line.push(b'\n');
    line
}

#[test]
fn a_line_of_exactly_one_mebibyte_is_accepted() {
    let mut peer = VsCodePeer::start(probing());
    peer.send_bytes(&padded_notification(MAX_LINE_BYTES))
        .unwrap();
    assert_eq!(state(&mut peer)["seq"], 1);
}

#[test]
fn a_line_over_one_mebibyte_ends_the_sidecar() {
    let mut peer = VsCodePeer::start(probing());
    // The write can fail once the sidecar has stopped reading.
    let _ = peer.send_bytes(&padded_notification(MAX_LINE_BYTES + 1));
    fails(&mut peer, "exceeds 1 MiB");

    // It does not wait for a line end that never comes.
    let mut peer = VsCodePeer::start(probing());
    let _ = peer.send_bytes(&vec![b'a'; 2 * MAX_LINE_BYTES]);
    fails(&mut peer, "exceeds 1 MiB");
}

#[test]
fn malformed_messages_end_the_sidecar() {
    let snapshot = VsCodePeer::spawn(Options::default()).initialize_params()["snapshot"].clone();
    let stale = json!({"method": "host.changed",
        "params": {"seq": 1, "cause": "config", "keys": [], "snapshot": snapshot}});
    let mut mismatched = stale.clone();
    mismatched["params"]["seq"] = json!(2);
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("not JSON", b"not json\n".to_vec()),
        ("empty line", b"\n".to_vec()),
        ("truncated", b"{\"id\":2,\"method\":\n".to_vec()),
        ("array", b"[]\n".to_vec()),
        (
            "two values",
            b"{\"method\":\"a\"}{\"method\":\"b\"}\n".to_vec(),
        ),
        ("not UTF-8", b"{\"method\":\"\xff\"}\n".to_vec()),
        ("id zero", b"{\"id\":0,\"method\":\"x\"}\n".to_vec()),
        ("fractional id", b"{\"id\":2.5,\"method\":\"x\"}\n".to_vec()),
        ("string id", b"{\"id\":\"2\",\"method\":\"x\"}\n".to_vec()),
        (
            "id too large",
            b"{\"id\":9007199254740992,\"method\":\"x\"}\n".to_vec(),
        ),
        (
            "reused id",
            b"{\"id\":1,\"method\":\"mcp.provide\",\"params\":{\"seq\":1}}\n".to_vec(),
        ),
        ("no method, no result", b"{\"id\":2}\n".to_vec()),
        (
            "result and error",
            b"{\"id\":2,\"result\":1,\"error\":{\"code\":\"c\",\"message\":\"m\"}}\n".to_vec(),
        ),
        (
            "response never requested",
            b"{\"id\":7,\"result\":null}\n".to_vec(),
        ),
        (
            "host.changed without snapshot",
            b"{\"method\":\"host.changed\",\"params\":{\"seq\":2}}\n".to_vec(),
        ),
        (
            "host.changed with a stale seq",
            format!("{stale}\n").into_bytes(),
        ),
        (
            "host.changed whose seq differs from its snapshot",
            format!("{mismatched}\n").into_bytes(),
        ),
    ];
    for (name, bytes) in cases {
        let mut peer = VsCodePeer::start(probing());
        peer.send_bytes(&bytes).unwrap();
        assert_eq!(peer.exit_code(WAIT), 1, "{name}");
        assert!(
            peer.stderr().contains("malformed extension host message"),
            "{name}"
        );
        // Nothing but well-formed lines was written before the exit.
        peer.drain();
    }
}

#[test]
fn recoverable_errors_are_answered_and_the_connection_continues() {
    let mut peer = VsCodePeer::start(probing());
    assert_eq!(
        code(&peer.call("no.such.method", json!({}))),
        "unknown_method"
    );
    assert_eq!(code(&peer.call("mcp.provide", json!({}))), "invalid_params");
    assert_eq!(
        code(&peer.call("mcp.provide", Value::Null)),
        "invalid_params"
    );
    assert_eq!(
        code(&peer.call("command.run", json!({"id": "workbench.action.quit"}))),
        "invalid_params"
    );
    assert_eq!(code(&peer.probe(json!({"op": "none"}))), "invalid_params");
    assert_eq!(code(&peer.probe(json!({"op": "panic"}))), "internal");
    assert_eq!(
        code(&peer.probe(json!({"op": "large", "bytes": 2 * MAX_LINE_BYTES}))),
        "too_large"
    );
    // Unknown and unusable notifications are skipped.
    peer.notify("test.unknown", json!({"x": 1}));
    peer.notify("$/cancel", json!({}));
    peer.notify("$/cancel", json!({"id": 4242}));
    peer.notify("panel.message", json!("not an object"));
    peer.notify("panel.closed", Value::Null);
    peer.notify("panel.message", json!({"message": "m".repeat(300 * 1024)}));
    let warning = peer.expect_notification("log");
    assert_eq!(warning["level"], "warning");
    let error = peer.call("no.such.method", json!({})).unwrap_err();
    assert!(
        error["message"].as_str().unwrap().contains(" / "),
        "bilingual: {error}"
    );
    assert_eq!(state(&mut peer)["seq"], 1);
}

#[test]
fn the_probe_is_refused_unless_the_process_was_started_for_tests() {
    let mut peer = VsCodePeer::start(Options::default());
    assert_eq!(code(&peer.probe(json!({"op": "state"}))), "unknown_method");
}

// --- routing ---------------------------------------------------------------

#[test]
fn host_changes_replace_the_snapshot_before_the_next_message_is_handled() {
    let mut options = probing();
    options.shim.declare("enabled", json!(false));
    let mut peer = VsCodePeer::start(options);
    assert_eq!(state(&mut peer)["configKeys"], json!(["enabled"]));
    for round in 2..40_u64 {
        peer.shim.trusted = round % 2 == 0;
        peer.host_changed("trust", &[]);
        // Sent right behind the change, answered from the new snapshot.
        let state = state(&mut peer);
        assert_eq!(
            (state["seq"].as_u64(), state["trusted"].as_bool()),
            (Some(round), Some(round % 2 == 0))
        );
    }
    let provided = peer.call("mcp.provide", json!({"seq": 39})).unwrap();
    assert_eq!(provided["seq"], 39);
    assert!(provided["definitions"].is_array());
}

#[test]
fn the_fixed_commands_reach_vs_code_only_as_named_actions() {
    let mut peer = VsCodePeer::start(probing());
    for (command, action) in [
        ("agentdesklink.openSettings", "focusPanel"),
        ("agentdesklink.openLogs", "showLog"),
        ("agentdesklink.openWorkspaceSettings", "openSettings"),
    ] {
        assert_eq!(
            peer.call("command.run", json!({"id": command})),
            Ok(Value::Null)
        );
        assert_eq!(
            peer.shim.seen.last().unwrap(),
            &("host.run".to_owned(), json!({"action": action}))
        );
    }
    // A failure in VS Code comes back as the command's error.
    peer.shim
        .failures
        .entry("host.run".into())
        .or_default()
        .push_back(("failed".into(), "no / いいえ".into()));
    let failed = peer.call("command.run", json!({"id": "agentdesklink.openLogs"}));
    assert_eq!(code(&failed), "failed");
}

#[test]
fn more_than_sixty_four_requests_in_flight_are_answered_busy() {
    let mut peer = VsCodePeer::start(probing());
    let sleepers: Vec<_> = (0..64)
        .map(|_| peer.request("$/probe", json!({"op": "sleep", "ms": 600_000})))
        .collect();
    assert_eq!(code(&peer.probe(json!({"op": "state"}))), "busy");
    for id in &sleepers {
        peer.cancel(*id);
    }
    for id in sleepers {
        assert_eq!(code(&peer.response(id)), "cancelled");
    }
    assert_eq!(state(&mut peer)["seq"], 1);
}

// --- cancellation ----------------------------------------------------------

#[test]
fn cancel_answers_the_request_with_cancelled_at_once() {
    let mut peer = VsCodePeer::start(probing());
    let id = peer.request("$/probe", json!({"op": "sleep", "ms": 600_000}));
    let other = peer.request("$/probe", json!({"op": "sleep", "ms": 600_000}));
    let started = Instant::now();
    peer.cancel(id);
    assert_eq!(code(&peer.response(id)), "cancelled");
    assert!(started.elapsed() < Duration::from_secs(5));
    // Cancelling again, or a finished or unknown request, does nothing.
    peer.cancel(id);
    peer.cancel(999);
    let quick = peer.probe(json!({"op": "sleep", "ms": 1}));
    assert_eq!(quick, Ok(json!({"slept": true})));
    peer.cancel(other);
    assert_eq!(code(&peer.response(other)), "cancelled");
    assert_eq!(state(&mut peer)["seq"], 1);
}

#[test]
fn a_cancel_that_crosses_the_response_yields_exactly_one_response() {
    let mut peer = VsCodePeer::start(probing());
    let (mut finished, mut cancelled) = (0, 0);
    for round in 0..300 {
        let id = peer.request("$/probe", json!({"op": "sleep", "ms": round % 3}));
        if round % 2 == 0 {
            thread::sleep(Duration::from_micros(200 * (round % 7)));
        }
        peer.cancel(id);
        match peer.response(id) {
            Ok(result) => {
                assert_eq!(result, json!({"slept": true}));
                finished += 1;
            }
            Err(error) => {
                assert_eq!(error["code"], "cancelled");
                cancelled += 1;
            }
        }
    }
    assert_eq!(finished + cancelled, 300);
    assert_eq!(state(&mut peer)["seq"], 1);
    peer.close_input();
    assert_eq!(peer.exit_code(EXIT_DEADLINE), 0);
    // `VsCodePeer` fails the test on a second response to any id.
    peer.drain();
}

#[test]
fn cancelling_a_request_withdraws_what_it_asked_of_the_shim() {
    let mut peer = VsCodePeer::start(manual());
    let id = peer.request(
        "$/probe",
        json!({"op": "call", "method": "ui.message", "params": {"text": "?"}}),
    );
    let (asked, params) = peer.expect_request("ui.message");
    assert_eq!(params, json!({"text": "?"}));
    peer.cancel(id);
    assert_eq!(code(&peer.response(id)), "cancelled");
    assert_eq!(peer.expect_notification("$/cancel"), json!({"id": asked}));
    // The answer the shim sends anyway is ignored.
    peer.respond(asked, json!("late"));
    assert_eq!(state(&mut peer)["seq"], 1);
}

#[test]
fn a_cancel_from_the_shim_that_crosses_the_shims_own_answer_is_harmless() {
    let mut peer = VsCodePeer::start(manual());
    for round in 0..150 {
        let id = peer.request(
            "$/probe",
            json!({"op": "call", "method": "ui.message", "params": {}}),
        );
        let (asked, _) = peer.expect_request("ui.message");
        if round % 2 == 0 {
            peer.cancel(id);
            peer.respond(asked, json!(round));
        } else {
            peer.respond(asked, json!(round));
            peer.cancel(id);
        }
        // Either the answer got through first or the cancellation did; a
        // cancelled request never reports anything but `cancelled`.
        match peer.response(id) {
            Ok(result) => assert_eq!(result, json!({"result": round})),
            Err(error) => assert_eq!(error["code"], "cancelled"),
        }
    }
    assert_eq!(state(&mut peer)["seq"], 1);
}

#[test]
fn a_deadline_toward_the_shim_cancels_the_request_and_ignores_the_late_answer() {
    let mut peer = VsCodePeer::start(manual());
    let id = peer.request(
        "$/probe",
        json!({"op": "call", "method": "host.run", "params": {"action": "showLog"}, "timeoutMs": 100}),
    );
    let (asked, _) = peer.expect_request("host.run");
    let result = peer.response(id).unwrap();
    assert_eq!(result["error"]["code"], "timeout");
    assert_eq!(peer.expect_notification("$/cancel"), json!({"id": asked}));
    peer.respond(asked, Value::Null);
    peer.respond_error(asked, "failed", "twice");
    assert_eq!(state(&mut peer)["seq"], 1);
}

// --- lifetime --------------------------------------------------------------

#[test]
fn end_of_input_ends_an_idle_sidecar_within_the_deadline() {
    let mut peer = VsCodePeer::start(probing());
    peer.close_input();
    assert_eq!(peer.exit_code(EXIT_DEADLINE), 0);
    assert!(peer.drain().is_empty());
}

#[test]
fn end_of_input_before_initialize_ends_the_sidecar() {
    let mut peer = VsCodePeer::spawn(Options::default());
    peer.close_input();
    assert_eq!(peer.exit_code(EXIT_DEADLINE), 0);
}

#[test]
fn end_of_input_with_requests_in_flight_in_both_directions_still_ends_in_time() {
    let mut peer = VsCodePeer::start(manual());
    for _ in 0..8 {
        peer.request("$/probe", json!({"op": "sleep", "ms": 600_000}));
        peer.request(
            "$/probe",
            json!({"op": "call", "method": "ui.message", "params": {}}),
        );
    }
    for _ in 0..8 {
        // Never answered: the modal is still open when VS Code goes away.
        peer.expect_request("ui.message");
    }
    peer.close_input();
    assert_eq!(
        peer.exit_code(EXIT_DEADLINE),
        0,
        "stderr: {}",
        peer.stderr()
    );
}

#[test]
fn end_of_input_while_the_shim_no_longer_reads_still_ends_in_time() {
    let mut peer = VsCodePeer::start(probing());
    peer.pause_output();
    let text = "p".repeat(64 * 1024);
    peer.request(
        "$/probe",
        json!({"op": "notify", "method": "panel.post", "params": {"text": text}, "count": 50}),
    );
    thread::sleep(Duration::from_millis(300));
    // The writer is stuck in a full pipe; the exit must not wait for it.
    peer.close_input();
    assert_eq!(
        peer.exit_code(EXIT_DEADLINE),
        0,
        "stderr: {}",
        peer.stderr()
    );
}

#[test]
fn shutdown_is_answered_and_the_sidecar_exits_without_end_of_input() {
    let mut peer = VsCodePeer::start(manual());
    let sleeper = peer.request("$/probe", json!({"op": "sleep", "ms": 600_000}));
    peer.request(
        "$/probe",
        json!({"op": "call", "method": "ui.message", "params": {}}),
    );
    peer.expect_request("ui.message");
    assert_eq!(peer.call("shutdown", json!({})), Ok(Value::Null));
    assert_eq!(peer.exit_code(EXIT_DEADLINE), 0);
    // Requests still in flight get no fabricated success.
    for message in peer.drain() {
        if let Message::Response { id, result } = message {
            assert!(id != sleeper || result.is_err());
        }
    }
}

// --- both directions at once ------------------------------------------------

#[test]
fn nested_requests_in_both_directions_complete() {
    let mut peer = VsCodePeer::start(manual());
    let calls: Vec<_> = (0..32)
        .map(|index| {
            peer.request(
                "$/probe",
                json!({"op": "call", "method": "ui.message", "params": {"index": index}}),
            )
        })
        .collect();
    for _ in 0..32 {
        let (asked, params) = peer.expect_request("ui.message");
        // While the sidecar waits for this answer, the shim asks it something
        // and needs the answer first.
        assert_eq!(state(&mut peer)["seq"], 1);
        peer.respond(asked, params["index"].clone());
    }
    let mut results: Vec<_> = calls
        .into_iter()
        .map(|id| peer.response(id).unwrap()["result"].as_u64().unwrap())
        .collect();
    results.sort_unstable();
    assert_eq!(results, (0..32).collect::<Vec<_>>());
}

#[test]
fn the_sidecar_keeps_reading_while_its_own_output_is_not_being_read() {
    let mut peer = VsCodePeer::start(manual());
    peer.pause_output();
    // 48 requests of 200 KiB, each of which makes the sidecar send 200 KiB
    // back as a request of its own. Neither pipe can hold that.
    let blob = "b".repeat(200 * 1024);
    let ids: Vec<_> = (0..48).map(|_| peer.allocate_id()).collect();
    let lines: Vec<_> = ids
        .iter()
        .map(|id| {
            let params =
                json!({"op": "call", "method": "ui.message", "params": {"id": id, "blob": blob}});
            format!(
                "{}\n",
                json!({"id": id, "method": "$/probe", "params": params})
            )
        })
        .collect();
    let mut input = peer.take_input();
    let (written, done) = channel();
    thread::spawn(move || {
        for line in lines {
            input.write_all(line.as_bytes()).unwrap();
        }
        input.flush().unwrap();
        let _ = written.send(input);
    });
    let input = done
        .recv_timeout(WAIT)
        .expect("the sidecar reads its input although nobody reads its output");
    peer.restore_input(input);
    peer.resume_output();
    for _ in 0..48 {
        let (asked, params) = peer.expect_request("ui.message");
        assert_eq!(params["blob"].as_str().unwrap().len(), blob.len());
        peer.respond(asked, params["id"].clone());
    }
    for id in ids {
        assert_eq!(peer.response(id).unwrap(), json!({"result": id}));
    }
}

#[test]
fn a_request_to_the_shim_under_the_state_lock_is_refused_instead_of_waiting() {
    let mut peer = VsCodePeer::start(probing());
    let result = peer.probe(json!({"op": "lockedCall", "method": "ui.message", "params": {}}));
    assert_eq!(code(&result), "internal");
    assert!(
        peer.shim
            .seen
            .iter()
            .all(|(method, _)| method != "ui.message")
    );
    // The lock was released and the sidecar still works.
    assert_eq!(state(&mut peer)["seq"], 1);
}

// --- send queue --------------------------------------------------------------

#[test]
fn a_stalled_shim_gets_the_newest_panel_post_one_mcp_change_and_a_count_of_dropped_log_lines() {
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("trace.jsonl");
    let mut peer = VsCodePeer::start(Options {
        trace: Some(trace.clone()),
        ..probing()
    });
    // The sidecar traces each probe response after queuing all its notifications.
    // Wait for that signal without draining the stalled output pipe.
    let wait_queued = |ids: &[u64]| {
        let deadline = Instant::now() + WAIT;
        loop {
            let text = std::fs::read_to_string(&trace).unwrap();
            let completed: Vec<_> = text
                .lines()
                .filter(|line| line.contains("$/probe"))
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|line| line["dir"] == "send" && line["type"] == "response")
                .filter_map(|line| line["id"].as_u64())
                .collect();
            if ids.iter().all(|id| completed.contains(id)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "waiting for probes {ids:?}, completed {completed:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    peer.pause_output();
    // The reader may already be reading one line. Two large non-coalesced
    // notifications hold the writer even if it finishes that first line.
    let fill = peer.request(
        "$/probe",
        json!({"op":"notify","method":"test.fill","params":{"text":"x".repeat(512 * 1024)},"count":2}),
    );
    wait_queued(&[fill]);
    let text = "p".repeat(64 * 1024);
    let posts = peer.request(
        "$/probe",
        json!({"op": "notify", "method": "panel.post", "params": {"text": text}, "count": 300}),
    );
    let changes = peer.request(
        "$/probe",
        json!({"op": "notify", "method": "mcp.changed", "count": 100}),
    );
    let logs = peer.request(
        "$/probe",
        json!({"op": "notify", "method": "log", "params": {"text": "line"}, "count": 1000}),
    );
    wait_queued(&[posts, changes, logs]);
    peer.resume_output();
    for (id, count) in [(fill, 2), (posts, 300), (changes, 100), (logs, 1000)] {
        assert_eq!(peer.response(id), Ok(json!({"sent": count})));
    }
    let seen = std::mem::take(&mut peer.shim.seen);
    let of = |wanted: &str| -> Vec<&Value> {
        seen.iter()
            .filter(|(method, _)| method == wanted)
            .map(|(_, params)| params)
            .collect()
    };

    let posts = of("panel.post");
    let indexes: Vec<_> = posts
        .iter()
        .map(|params| params["message"]["index"].as_u64().unwrap())
        .collect();
    assert!(
        indexes.windows(2).all(|pair| pair[0] < pair[1]),
        "{indexes:?}"
    );
    assert_eq!(indexes.last(), Some(&299), "the newest post always arrives");
    assert!(
        indexes.len() <= 20,
        "{} of 300 posts were sent",
        indexes.len()
    );

    assert_eq!(of("mcp.changed").len(), 1);

    let logs = of("log");
    let dropped: u64 = logs
        .iter()
        .map(|params| params["dropped"].as_u64().unwrap_or(0))
        .sum();
    assert!(
        dropped > 0 && logs.len() <= 256,
        "{} lines, {dropped} dropped",
        logs.len()
    );
    assert_eq!(
        logs.len() as u64 + dropped,
        1000,
        "every line is delivered or counted"
    );
    assert_eq!(logs.last().unwrap()["text"], "line 999");
    assert!(logs.iter().all(|params| params["level"] == "info"));
}

#[test]
fn overflowing_the_send_queue_ends_the_sidecar() {
    let mut peer = VsCodePeer::start(manual());
    peer.pause_output();
    peer.request("$/probe", json!({"op": "sleep", "ms": 600_000}));
    // 600 requests to a shim that reads nothing: at most 256 may wait.
    peer.request(
        "$/probe",
        json!({"op": "calls", "method": "ui.message", "params": {"blob": "b".repeat(8 * 1024)}, "count": 600}),
    );
    fails(&mut peer, "send queue overflowed");
}

// --- trace and coexistence ---------------------------------------------------

#[test]
fn the_trace_records_message_shapes_without_string_contents() {
    let directory = tempfile::tempdir().unwrap();
    let trace = directory.path().join("trace.jsonl");
    let mut options = Options {
        trace: Some(trace.clone()),
        extension_path: "/home/someone/private-extension-path".into(),
        ..probing()
    };
    options.shim.declare(
        "browserProxyServer",
        json!("http://user:hunter2@proxy.example"),
    );
    options.shim.global_state.insert(
        "agentdesklink.installedBrowser".into(),
        json!("SECRET-MEMENTO"),
    );
    let mut peer = VsCodePeer::start(options);
    peer.call("mcp.provide", json!({"seq": 1})).unwrap();
    peer.call("command.run", json!({"id": "agentdesklink.openLogs"}))
        .unwrap();
    peer.probe(
        json!({"op": "notify", "method": "log", "params": {"text": "SECRET-LOG"}, "count": 1}),
    )
    .unwrap();
    peer.expect_notification("log");
    assert_eq!(peer.call("shutdown", json!({})), Ok(Value::Null));
    assert_eq!(peer.exit_code(EXIT_DEADLINE), 0);

    let text = std::fs::read_to_string(&trace).unwrap();
    for secret in [
        "hunter2",
        "SECRET",
        "private-extension-path",
        "test-machine",
        "proxy.example",
    ] {
        assert!(!text.contains(secret), "the trace contains {secret}");
    }
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let find = |direction: &str, kind: &str, method: &str| {
        lines
            .iter()
            .find(|line| {
                line["dir"] == direction && line["type"] == kind && line["method"] == method
            })
            .unwrap_or_else(|| panic!("no {direction} {kind} {method} in {text}"))
    };
    assert_eq!(
        find("recv", "request", "initialize")["params"]["protocol"],
        1
    );
    assert_eq!(
        find("send", "response", "initialize")["result"]["protocol"],
        1
    );
    assert_eq!(
        find("send", "response", "mcp.provide")["result"],
        json!({"seq": 1, "definitions": []})
    );
    assert_eq!(
        find("recv", "request", "command.run")["params"]["id"],
        "agentdesklink.openLogs"
    );
    assert_eq!(
        find("send", "request", "host.run")["params"]["action"],
        "showLog"
    );
    assert!(find("recv", "response", "host.run")["result"].is_null());
    find("send", "notification", "log");
    assert_eq!(lines.first().unwrap()["event"], "start");
    assert_eq!(lines.last().unwrap()["event"], "end");
    assert_eq!(lines.last().unwrap()["detail"], "clean");
}

#[test]
fn the_other_entry_points_are_unaffected() {
    let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
    let version = Command::new(&executable).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("agentdesklink {} (native)", env!("CARGO_PKG_VERSION"))
    );
    // The flag takes no arguments; with one it is not the sidecar.
    let extra = Command::new(&executable)
        .args(["--host-extension", "extra"])
        .output()
        .unwrap();
    assert!(!extra.status.success());
    assert!(extra.stdout.is_empty());
}
