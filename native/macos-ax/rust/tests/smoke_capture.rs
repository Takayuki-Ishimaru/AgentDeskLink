//! Manual macOS smoke (was tools/capture-smoke.mjs): captures ONLY the synthetic ADLFixture app.
//!
//! Needs `native/macos-ax/build.sh` output, Accessibility and an existing Screen Recording
//! permission (no prompt is requested), and a quiet desktop:
//!   cargo test --test smoke_capture -- --ignored --nocapture
#![cfg(target_os = "macos")]

#[path = "support/peer.rs"]
mod peer;

use peer::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

fn frame_hash(frame: &Value) -> String {
    Sha256::digest(frame["result"]["png_base64"].as_str().expect("png_base64").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Session {
    owner: Value,
    hash: String,
    epoch: Value,
}

#[test]
#[ignore = "manual macOS smoke: needs build/ADLFixture.app, the helper, Screen Recording permission and a quiet desktop"]
fn capture_of_the_synthetic_fixture_is_default_off_exact_and_non_interfering() {
    let timeout = Duration::from_secs(10);
    let app = fixture_executable().to_string_lossy().into_owned();
    let base = ["--app-id", "local.agentdesklink.fixture", "--app-path", app.as_str()];
    let mut checks = Checks::default();
    let mut fixture = Peer::spawn::<&str>(&fixture_executable(), &[], timeout, Stderr::Discard);
    let ready = fixture.next();
    assert_eq!(ready["ready"], true);
    let mut default_helper = Peer::spawn(&helper_executable(), &base, timeout, Stderr::Discard);
    let mut disabled = Value::Null;
    // AppKit announces ready before its accessibility windows finish materializing.
    for _ in 0..20 {
        disabled = default_helper.call("discover", json!({}));
        if disabled["ok"] == true {
            break;
        }
        assert_eq!(disabled["error"]["code"], "E_TARGET_NOT_FOUND", "{disabled}");
        pause(100);
    }
    assert_eq!(disabled["ok"], true, "{disabled}");
    assert_eq!(disabled["result"]["visual_capture"], false);
    assert!(disabled["result"]["targets"].as_array().unwrap().iter().all(|t| !truthy(&t["capture_only"])));
    checks.pass("native capture is default-off");
    default_helper.kill();

    let mut visual_args: Vec<&str> = base.to_vec();
    visual_args.push("--visual-enabled");
    let mut helper = Peer::spawn(&helper_executable(), &visual_args, timeout, Stderr::Discard);
    let mut discovery = Value::Null;
    for _ in 0..20 {
        discovery = helper.call("discover", json!({}));
        let has_capture = discovery["result"]["targets"]
            .as_array()
            .is_some_and(|targets| targets.iter().any(|t| truthy(&t["capture_only"])));
        if discovery["ok"] == true && has_capture {
            break;
        }
        pause(100);
    }
    assert_eq!(discovery["ok"], true);
    if !truthy(&discovery["result"]["visual_capture"]) {
        panic!("BLOCKED: existing Screen Recording permission is absent; no permission prompt was requested.");
    }
    let targets: Vec<Value> = discovery["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| truthy(&t["capture_only"]) && !truthy(&t["window"]["minimized"]))
        .cloned()
        .collect();
    assert!(!targets.is_empty());
    // Establish the baseline after launching the test fixture. The monitor is read-only.
    let mut monitor = Peer::spawn::<&str>(&build_path("adl-macos-monitor"), &[], timeout, Stderr::Discard);
    let baseline = monitor.next();
    assert_eq!(baseline["ready"], true, "foreground/focus/cursor probe must be available");
    assert!(targets.iter().all(|t| t["application_id"] == "local.agentdesklink.fixture"));
    assert!(discovery["result"]["targets"].as_array().unwrap().iter().any(|t| !truthy(&t["capture_only"])));
    checks.pass("separate ScreenCaptureKit capture targets discovered");

    let mut sessions: Vec<Session> = Vec::new();
    for target in &targets {
        let open = helper.call("open", json!({"target_id": target["target_id"], "mode": "background_semantic"}));
        assert_eq!(open["ok"], true, "{}", json!({"target": target, "open": open}));
        let owner = json!({"target_id": target["target_id"], "session_id": open["result"]["session_id"]});
        let snapshot = helper.call("snapshot", owner.clone());
        assert_eq!(snapshot["ok"], true);
        assert_eq!(snapshot["result"]["elements"], json!([]));
        let frame = helper.call("capture", owner.clone());
        assert_eq!(frame["ok"], true);
        let png = base64_decode(frame["result"]["png_base64"].as_str().unwrap());
        assert_eq!(&png[..8], [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert!(
            width > 0 && height > 0 && width <= 4096 && height <= 4096 && u64::from(width) * u64::from(height) <= 4_194_304
                && png.len() <= 8 * 1024 * 1024
        );
        assert_eq!(width as f64, number(&frame["result"]["viewport"]["width"]));
        assert_eq!(height as f64, number(&frame["result"]["viewport"]["height"]));
        assert_eq!(frame["result"]["coordinate_space"], "window_pixels");
        assert_eq!(frame["result"]["source_to_desktop"]["coordinate_space"], "desktop_points_top_left");
        assert!(
            number(&frame["result"]["source_to_desktop"]["scale_x"]) > 0.0
                && number(&frame["result"]["source_to_desktop"]["scale_y"]) > 0.0
        );
        assert_eq!(frame["result"]["redacted"], false);
        checks.pass("real synthetic-window PNG and desktop transform");
        sessions.push(Session { owner: owner.clone(), hash: frame_hash(&frame), epoch: frame["result"]["surface_epoch"].clone() });
        let physical = helper.call(
            "act",
            merged(&owner, json!({"expected_revision": 0, "action": "click", "element_id": "anything"})),
        );
        assert_eq!(physical["ok"], false);
        assert_eq!(physical["error"]["code"], "E_UNSUPPORTED_ACTION");
        checks.pass("capture-only target rejects semantic mutations");
    }

    for window in ready["windows"].as_array().expect("fixture windows") {
        fixture.send(&json!({"op": "set", "index": window["index"], "value": "Synthetic capture update"}));
    }
    pause(100);
    for session in &sessions {
        let frame = helper.call("capture", session.owner.clone());
        assert_eq!(frame["ok"], true);
        assert_ne!(frame_hash(&frame), session.hash);
        assert_eq!(frame["result"]["surface_epoch"], session.epoch);
        checks.pass("repeated frames observe changed fixture pixels at stable geometry");
    }

    monitor.close_input();
    let interference = monitor.next();
    assert!(number(&interference["samples"]) > 0.0);
    assert_eq!(interference["probe_errors"], 0);
    assert_eq!(interference["changed_samples"], 0);
    checks.pass("capture preserves foreground, AX focus and cursor");

    for window in ready["windows"].as_array().unwrap() {
        fixture.send(&json!({"op": "close", "index": window["index"]}));
    }
    pause(350);
    for session in &sessions {
        let stale = helper.call("capture", session.owner.clone());
        assert_eq!(stale["ok"], false);
        let code = stale["error"]["code"].as_str().unwrap_or("");
        assert!(["E_TARGET_NOT_FOUND", "E_UNSUPPORTED_ACTION"].contains(&code), "{stale}");
        checks.pass("closed exact capture target is rejected");
    }
    for window in ready["windows"].as_array().unwrap() {
        fixture.send(&json!({"op": "reopen", "index": window["index"]}));
    }
    pause(100);
    let recreated = helper.call("discover", json!({}));
    assert_eq!(recreated["ok"], true);
    let new_ids: Vec<&Value> = recreated["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| truthy(&t["capture_only"]) && !truthy(&t["window"]["minimized"]))
        .map(|t| &t["target_id"])
        .collect();
    assert!(!new_ids.is_empty());
    assert!(targets.iter().all(|t| !new_ids.contains(&&t["target_id"])));
    checks.pass("same-title recreated windows receive new opaque targets");
    for session in &sessions {
        let stale = helper.call("capture", session.owner.clone());
        assert_eq!(stale["ok"], false);
        let code = stale["error"]["code"].as_str().unwrap_or("");
        assert!(["E_TARGET_NOT_FOUND", "E_UNSUPPORTED_ACTION"].contains(&code), "{stale}");
        let closed = helper.call("close", session.owner.clone());
        assert_eq!(closed["ok"], true);
    }
    checks.pass("sessions close after target retirement");
    fixture.write(&json!({"op": "quit"}));
    println!("{0}/{0} real macOS synthetic capture checks passed", checks.count());
}
