//! Manual macOS smoke (was tools/interactive-smoke.mjs). Physical input is authorized ONLY inside
//! this test's own synthetic ADLFixture window: real drag/scroll, click/fill, target/focus/hover
//! rejection, cancellation after a real mouse-down, EOF release, and real token/proof expiry.
//!
//! Run it only when no other native GUI test uses the same desktop, after `native/macos-ax/build.sh`:
//!   cargo test --test smoke_interactive -- --ignored --nocapture
#![cfg(target_os = "macos")]

#[path = "support/peer.rs"]
mod peer;

use peer::*;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};

const LONG_TIMEOUT: Duration = Duration::from_secs(12);

struct Smoke {
    fixture: Peer,
    helper: Peer,
    owner: Value,
    chosen_id: Value,
    revision: Value,
    point: (f64, f64),
    base: Vec<String>,
    policy: String,
    controls: PathBuf,
    checks: Checks,
}

fn contains(target: &Value, p: &Value) -> bool {
    let b = &target["window"]["bounds"];
    let (x, y) = (number(&p["x"]), number(&p["y"]));
    x >= number(&b["x"]) && x < number(&b["x"]) + number(&b["width"]) && y >= number(&b["y"]) && y < number(&b["y"]) + number(&b["height"])
}

fn source_point(p: &Value, f: &Value) -> Value {
    let t = &f["source_to_desktop"];
    json!({
        "x": (number(&p["x"]) - number(&t["origin_x"])) / number(&t["scale_x"]),
        "y": (number(&p["y"]) - number(&t["origin_y"])) / number(&t["scale_y"]),
    })
}

fn drag(x0: f64, x1: f64, y: f64, ms: u64) -> Value {
    json!([{"x": x0, "y": y, "t_ms": 0}, {"x": x1, "y": y, "t_ms": ms}])
}

impl Smoke {
    fn helper_args(&self) -> Vec<String> {
        let mut args = self.base.clone();
        args.extend(["--visual-enabled".into(), "--controls-file".into(), self.controls.to_string_lossy().into_owned()]);
        args.extend(["--interactive-config".into(), self.policy.clone()]);
        args
    }

    fn spawn_helper(&self) -> Peer {
        Peer::spawn(&helper_executable(), &self.helper_args(), LONG_TIMEOUT, Stderr::Inherit)
    }

    fn state(&mut self) -> Value {
        let reply = self.fixture.send(&json!({"op": "state"}));
        reply["windows"].as_array().and_then(|w| w.iter().find(|w| w["index"] == 0)).cloned().expect("window 0")
    }

    fn frame(&mut self) -> Value {
        let reply = self.helper.call("capture", self.owner.clone());
        success(&reply);
        assert_true(&reply["result"]["input_token"], "capture returns an input token");
        reply["result"].clone()
    }

    fn prepare(&mut self, action: &str, which: &str, expected_target: Option<Value>) -> Value {
        let f = self.frame();
        let s = self.state();
        let mut extra = json!({
            "input_token": f["input_token"], "point": source_point(&s["points"][which], &f), "action": action,
        });
        if let Some(target) = expected_target {
            extra["expected_target"] = target;
        }
        self.helper.call("prepare_input", merged(&self.owner, extra))
    }

    fn commit(&mut self, proof: &Value, extra: Value) -> Value {
        let base = merged(&self.owner, json!({"confirmation_id": proof["result"]["confirmation_id"]}));
        self.helper.call("commit_input", merged(&base, extra))
    }

    /// Failed proofs quarantine the session; close and reopen before the next independent scenario.
    fn reopen(&mut self) {
        self.helper.call("close", self.owner.clone());
        self.open_chosen();
    }

    fn open_chosen(&mut self) {
        let r = self.helper.call("open", json!({"target_id": self.chosen_id, "mode": "interactive_desktop"}));
        success(&r);
        self.owner = json!({"target_id": self.chosen_id, "session_id": r["result"]["session_id"]});
        let snap = self.helper.call("snapshot", self.owner.clone());
        success(&snap);
        self.revision = snap["result"]["revision"].clone();
    }

    fn gesture(&mut self, f: &Value, kind: &str, points: Value, extra: Value) -> Value {
        let base = merged(
            &self.owner,
            json!({
                "expected_revision": self.revision, "input_token": f["input_token"],
                "surface_id": "canvas", "kind": kind, "points": points,
            }),
        );
        self.helper.call("gesture", merged(&base, extra))
    }

    /// A drag request on the canvas for the current session (not sent).
    fn gesture_message(&self, id: &str, f: &Value, duration_ms: u64) -> Value {
        let (px, py) = self.point;
        merged(
            &self.owner,
            json!({
                "op": "gesture", "request_id": id, "expected_revision": self.revision,
                "input_token": f["input_token"], "surface_id": "canvas", "kind": "drag",
                "points": drag(px - 20.0, px + 20.0, py, duration_ms),
            }),
        )
    }

    /// Wait until the fixture has seen a new mouse-down (the driver pressed).
    fn wait_pressed(&mut self, downs_before: f64) -> bool {
        for _ in 0..100 {
            if number(&self.state()["input"]["downs"]) > downs_before {
                return true;
            }
            pause(20);
        }
        false
    }

    fn pass(&mut self, label: &str) {
        self.checks.pass(label);
    }

    fn hold_then(&mut self, hold: &str, release: &str, body: impl FnOnce(&mut Smoke)) {
        self.fixture.send(&json!({"op": hold}));
        pause(60);
        body(self);
        self.fixture.send(&json!({"op": release}));
        pause(60);
    }
}

impl Drop for Smoke {
    fn drop(&mut self) {
        if truthy(&self.owner) {
            self.helper.write(&request("close", self.owner.clone()));
            let _ = self.helper.try_next();
        }
        self.fixture.write(&json!({"op": "quit"}));
        let _ = fs::remove_file(&self.controls);
    }
}

#[test]
#[ignore = "manual macOS smoke: sends real input into the synthetic ADLFixture window; needs a quiet desktop"]
fn interactive_input_is_confined_to_the_synthetic_fixture_and_always_released() {
    let controls = build_path("interactive-controls.json");
    fs::write(
        &controls,
        json!({
            "FixtureText": {"role": "textbox", "allowed": ["fill"]},
            "FixtureButton": {"role": "button", "allowed": ["click"]},
        })
        .to_string(),
    )
    .expect("write controls file");
    let app = fixture_executable().to_string_lossy().into_owned();
    let base: Vec<String> =
        ["--app-id", "local.agentdesklink.fixture", "--app-path", app.as_str()].iter().map(|s| (*s).to_owned()).collect();
    let mut fixture = Peer::spawn::<&str>(&fixture_executable(), &[], LONG_TIMEOUT, Stderr::Inherit);
    assert!(truthy(&fixture.next()["ready"]));
    fixture.send(&json!({"op": "foreground", "index": 0}));
    pause(150);
    // Placeholder until the real helper is started below.
    let helper = Peer::spawn::<&str>(std::path::Path::new("/usr/bin/true"), &[], LONG_TIMEOUT, Stderr::Discard);
    let mut smoke = Smoke {
        fixture,
        helper,
        owner: Value::Null,
        chosen_id: Value::Null,
        revision: Value::Null,
        point: (0.0, 0.0),
        base: base.clone(),
        policy: String::new(),
        controls,
        checks: Checks::default(),
    };

    // A preliminary helper only measures the canvas region in source pixels.
    let mut visual_args = base.clone();
    visual_args.push("--visual-enabled".into());
    let mut preliminary = Peer::spawn(&helper_executable(), &visual_args, LONG_TIMEOUT, Stderr::Inherit);
    let mut found = Value::Null;
    for _ in 0..20 {
        found = preliminary.call("discover", json!({}));
        let capture = found["result"]["targets"].as_array().is_some_and(|t| t.iter().any(|t| truthy(&t["capture_only"])));
        if found["ok"] == true && capture {
            break;
        }
        pause(100);
    }
    success(&found);
    let s = smoke.state();
    let target = found["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| truthy(&t["capture_only"]) && !truthy(&t["window"]["minimized"]) && contains(t, &s["points"]["button"]))
        .cloned()
        .expect("a capture target under the fixture button");
    let opened = preliminary.call("open", json!({"target_id": target["target_id"], "mode": "background_semantic"}));
    success(&opened);
    let preliminary_owner = json!({"target_id": target["target_id"], "session_id": opened["result"]["session_id"]});
    let first = preliminary.call("capture", preliminary_owner.clone());
    success(&first);
    let center = source_point(&s["points"]["canvas"], &first["result"]);
    let (cx, cy) = (number(&center["x"]), number(&center["y"]));
    smoke.point = (cx, cy);
    let region = json!({"x": cx - 50.0, "y": cy - 30.0, "width": 100, "height": 60});
    preliminary.call("close", preliminary_owner);
    preliminary.kill();
    smoke.policy = json!({
        "enabled": true,
        "surfaces": [{"id": "canvas", "region": region, "kinds": ["drag", "swipe"], "swipe_backend": "scroll"}],
    })
    .to_string();
    smoke.helper = smoke.spawn_helper();
    let (px, py) = smoke.point;

    let discover = smoke.helper.call("discover", json!({}));
    success(&discover);
    assert_eq!(discover["result"]["interactive_input"], true);
    for t in discover["result"]["targets"].as_array().unwrap().iter().filter(|t| truthy(&t["capture_only"])) {
        let backends = t["gesture_backends"].as_array().unwrap();
        assert!(backends.contains(&json!("mouse_drag")) && backends.contains(&json!("scroll_swipe")));
        assert!(!backends.contains(&json!("touch")));
    }
    smoke.pass("explicit interactive capability advertises mouse and scroll, never touch");
    let chosen = discover["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| truthy(&t["capture_only"]) && !truthy(&t["window"]["minimized"]) && contains(t, &s["points"]["button"]))
        .cloned()
        .expect("chosen target");
    smoke.chosen_id = chosen["target_id"].clone();

    smoke.fixture.send(&json!({"op": "background-window"}));
    pause(80);
    let background = smoke.fixture.send(&json!({"op": "state"}))["windows"]
        .as_array()
        .and_then(|w| w.iter().find(|w| w["index"] == 9).cloned())
        .expect("background window");
    let background_discover = smoke.helper.call("discover", json!({}));
    success(&background_discover);
    let background_target = background_discover["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| truthy(&t["capture_only"]) && contains(t, &background["points"]["canvas"]))
        .cloned()
        .expect("background target");
    let background_open =
        smoke.helper.call("open", json!({"target_id": background_target["target_id"], "mode": "interactive_desktop"}));
    refused(&background_open, &["E_INTERFERENCE_RISK"]);
    smoke.pass("same-app exposed background window cannot acquire foreground input");
    smoke.fixture.send(&json!({"op": "close", "index": 9}));
    smoke.fixture.send(&json!({"op": "foreground", "index": 0}));
    pause(80);
    smoke.open_chosen();

    // Three pipelined requests stay serial across nested run-loop waits.
    let pipeline = [("capture", request_id()), ("snapshot", request_id()), ("capture", request_id())];
    for (op, id) in &pipeline {
        smoke.helper.write(&merged(&smoke.owner, json!({"op": op, "request_id": id})));
    }
    for (op, id) in &pipeline {
        let reply = smoke.helper.next();
        success(&reply);
        assert_eq!(reply["request_id"], json!(id));
        assert_eq!(reply["result"].get("png_base64").is_some(), *op == "capture");
    }
    smoke.pass("pipelined capture and snapshot remain serial across nested run-loop waits");

    let mut second = smoke.spawn_helper();
    let second_discover = second.call("discover", json!({}));
    success(&second_discover);
    let other = second_discover["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| truthy(&t["capture_only"]) && !truthy(&t["window"]["minimized"]))
        .cloned()
        .expect("another capture target");
    let lease = second.call("open", json!({"target_id": other["target_id"], "mode": "interactive_desktop"}));
    refused(&lease, &["E_INTERFERENCE_RISK"]);
    smoke.pass("second helper cannot acquire the cross-process input lease");
    second.kill();

    // Canvas drag.
    let mut f = smoke.frame();
    let mut before = smoke.state();
    let mut result = smoke.gesture(&f, "drag", drag(px - 20.0, px + 20.0, py, 200), json!({}));
    success(&result);
    pause(70);
    let mut after = smoke.state();
    assert_true(&result["result"]["released_input"], "released input");
    assert_eq!(result["result"]["kind"], "drag");
    assert_eq!(result["result"]["points_executed"], 2);
    assert!(
        number(&after["input"]["downs"]) > number(&before["input"]["downs"])
            && number(&after["input"]["drags"]) > number(&before["input"]["drags"])
            && number(&after["input"]["ups"]) > number(&before["input"]["ups"])
    );
    smoke.pass("physical synthetic canvas drag receives down, motion and released mouse-up");

    // Scroll swipe.
    f = smoke.frame();
    before = smoke.state();
    let swipe = json!([{"x": px, "y": py - 20.0, "t_ms": 0}, {"x": px, "y": py + 20.0, "t_ms": 200}]);
    result = smoke.gesture(&f, "swipe", swipe, json!({"swipe_backend": "scroll"}));
    success(&result);
    pause(70);
    after = smoke.state();
    assert_eq!(result["result"]["backend"], "scroll_swipe");
    assert!(number(&after["input"]["scrolls"]) > number(&before["input"]["scrolls"]));
    smoke.pass("scroll swipe uses real wheel events without claiming multitouch");

    // Safe click through a one-shot proof.
    let run_search = json!({"role": "button", "name": "Run search"});
    let mut proof = smoke.prepare("click", "button", Some(run_search.clone()));
    success(&proof);
    assert_eq!(proof["result"]["target"]["role"], "button");
    assert_true(&proof["result"]["pointer_on_target"], "pointer on target");
    let ttl = number(&proof["result"]["expires_in_ms"]);
    assert!(ttl > 29000.0 && ttl <= 30000.0);
    smoke.pass("post-hover confirmation identifies exact safe control and has bounded 30 second TTL");
    smoke.frame();
    before = smoke.state();
    result = smoke.commit(&proof, json!({}));
    success(&result);
    pause(50);
    after = smoke.state();
    assert_eq!(number(&after["clicks"]), number(&before["clicks"]) + 1.0);
    smoke.pass("surrounding-image capture preserves one-shot proof and safe click commits");
    let replay = smoke.commit(&proof, json!({}));
    refused(&replay, &["E_STALE_STATE"]);
    smoke.pass("confirmation replay is refused");

    // Ownership-journal recovery must not release input a human holds.
    smoke.helper.call("close", smoke.owner.clone());
    smoke.fixture.send(&json!({"op": "hold-left"}));
    pause(60);
    before = smoke.state();
    let (status, _) = release_input(&helper_executable());
    after = smoke.state();
    smoke.fixture.send(&json!({"op": "release-left"}));
    pause(60);
    assert_eq!(status, 0);
    assert_true(&after["held"]["left"], "human-held left button stays held");
    assert_eq!(after["input"]["ups"], before["input"]["ups"]);
    smoke.pass("empty ownership journal preserves human-held mouse button");

    smoke.fixture.send(&json!({"op": "hold-key"}));
    pause(60);
    let (status, _) = release_input(&helper_executable());
    after = smoke.state();
    smoke.fixture.send(&json!({"op": "release-key"}));
    pause(60);
    assert_eq!(status, 0);
    assert_true(&after["held"]["key0"], "human-held key stays held");
    smoke.pass("empty ownership journal preserves human-held key");

    smoke.helper.call("close", smoke.owner.clone());
    smoke.hold_then("hold-extra", "release-extra", |s| {
        let held = s.helper.call("open", json!({"target_id": s.chosen_id, "mode": "interactive_desktop"}));
        refused(&held, &["E_INTERFERENCE_RISK"]);
    });
    smoke.pass("held extra mouse button blocks interactive session entry");

    smoke.open_chosen();
    smoke.hold_then("hold-extra", "release-extra", |s| {
        let held = s.helper.call("capture", s.owner.clone());
        refused(&held, &["E_INTERFERENCE_RISK"]);
    });
    smoke.pass("fresh capture cannot re-arm over a held extra mouse button");

    smoke.reopen();
    smoke.hold_then("hold-key", "release-key", |s| {
        let held = s.helper.call("capture", s.owner.clone());
        refused(&held, &["E_INTERFERENCE_RISK"]);
    });
    smoke.pass("fresh capture cannot re-arm over a held physical key");

    smoke.reopen();
    smoke.fixture.send(&json!({"op": "canvas-button"}));
    f = smoke.frame();
    before = smoke.state();
    result = smoke.gesture(&f, "drag", drag(px - 1.0, px + 1.0, py, 100), json!({}));
    refused(&result, &["E_POLICY_DENIED"]);
    smoke.pass("gesture refuses ordinary interactive controls inside trusted canvas");
    assert_eq!(smoke.state()["clicks"], before["clicks"]);
    smoke.fixture.send(&json!({"op": "clear-canvas-button"}));

    smoke.reopen();
    proof = smoke.prepare("click", "button", Some(run_search.clone()));
    success(&proof);
    before = smoke.state();
    smoke.fixture.send(&json!({"op": "nudge-pointer"}));
    pause(60);
    let interfered_capture = smoke.helper.call("capture", smoke.owner.clone());
    let interfered_commit = smoke.commit(&proof, json!({}));
    refused(&interfered_capture, &["E_FOCUS_CHANGED"]);
    refused(&interfered_commit, &["E_STALE_STATE"]);
    smoke.pass("surrounding-image capture cannot erase untagged pointer interference");
    assert_eq!(smoke.state()["clicks"], before["clicks"]);

    // Plain Unicode fill.
    let reference = json!({"role": "textbox", "name": "Reference"});
    smoke.reopen();
    proof = smoke.prepare("fill", "field", Some(reference.clone()));
    success(&proof);
    result = smoke.commit(&proof, json!({"value": "Plain Unicode 界🙂"}));
    success(&result);
    pause(80);
    after = smoke.state();
    assert_eq!(after["field"], "Plain Unicode 界🙂");
    smoke.pass("physical fill focuses exact field and sends plain Unicode without clipboard");

    smoke.reopen();
    proof = smoke.prepare("fill", "field", Some(reference.clone()));
    success(&proof);
    let long_value = "界🙂".repeat(36);
    result = smoke.commit(&proof, json!({"value": long_value}));
    success(&result);
    assert_eq!(result["result"]["action"], "fill");
    smoke.pass("multi-chunk Unicode fill preserves every scalar and exact caret");
    assert_eq!(smoke.state()["field"], json!(long_value));

    smoke.reopen();
    proof = smoke.prepare("fill", "field", Some(reference.clone()));
    success(&proof);
    result = smoke.commit(&proof, json!({"value": ""}));
    success(&result);
    assert_eq!(result["result"]["released_input"], true);
    smoke.pass("empty plain fill uses verified selection and owned delete key");
    assert_eq!(smoke.state()["field"], "");

    smoke.fixture.send(&json!({"op": "reset-field"}));
    smoke.reopen();
    proof = smoke.prepare("fill", "field", Some(reference.clone()));
    success(&proof);
    assert_eq!(proof["result"]["focus_matches_target"], false);
    smoke.fixture.send(&json!({"op": "focus-trap"}));
    result = smoke.commit(&proof, json!({"value": "MUST_NOT_APPEAR"}));
    refused(&result, &["E_STALE_STATE"]);
    assert_true(&result["may_have_executed"], "may_have_executed");
    smoke.pass("click-focus handler cannot replace prepare-time identity before typing");
    assert_eq!(smoke.state()["field"], "Initial-0");

    for kind in ["name", "geometry", "editable", "focus", "caret", "value"] {
        smoke.fixture.send(&json!({"op": "reset-field"}));
        smoke.reopen();
        proof = smoke.prepare("fill", "field", Some(reference.clone()));
        success(&proof);
        smoke.fixture.send(&json!({"op": "typing-trap", "kind": kind}));
        result = smoke.commit(&proof, json!({"value": long_value}));
        after = smoke.state();
        refused(&result, &["E_STALE_STATE", "E_POLICY_DENIED", "E_FOCUS_CHANGED", "E_PARTIAL_EXECUTION"]);
        assert_true(&result["may_have_executed"], "may_have_executed");
        assert_ne!(after["field"], json!(long_value));
        assert!(!truthy(&after["held"]["key0"]) && !truthy(&after["held"]["left"]));
        smoke.pass(&format!("per-chunk {kind} change halts typing before remaining text"));
    }

    smoke.fixture.send(&json!({"op": "reset-field"}));
    smoke.reopen();
    smoke.fixture.send(&json!({"op": "focus-field"}));
    smoke.fixture.send(&json!({"op": "select-all-range"}));
    proof = smoke.prepare("fill", "field", Some(reference.clone()));
    success(&proof);
    smoke.fixture.send(&json!({"op": "select-range"}));
    result = smoke.commit(&proof, json!({"value": "MUST_NOT_APPEAR"}));
    refused(&result, &["E_STALE_STATE"]);
    smoke.pass("caret-only change revokes prepared typing before dispatch");
    assert_ne!(smoke.state()["field"], "MUST_NOT_APPEAR");

    smoke.reopen();
    proof = smoke.prepare("fill", "readonly", None);
    refused(&proof, &["E_POLICY_DENIED"]);
    smoke.pass("read-only control never yields input confirmation");

    smoke.reopen();
    proof = smoke.prepare("click", "button", Some(json!({"role": "textbox", "name": "Wrong target"})));
    refused(&proof, &["E_STALE_STATE"]);
    smoke.pass("wrong intended target is rejected before click");

    smoke.reopen();
    proof = smoke.prepare("fill", "field", Some(reference.clone()));
    success(&proof);
    smoke.fixture.send(&json!({"op": "focus-canvas"}));
    result = smoke.commit(&proof, json!({"value": "MUST_NOT_APPEAR"}));
    refused(&result, &["E_FOCUS_CHANGED"]);
    smoke.pass("focus change revokes prepared typing before dispatch");
    assert_ne!(smoke.state()["field"], "MUST_NOT_APPEAR");

    smoke.reopen();
    smoke.fixture.send(&json!({"op": "clear-overlay"}));
    smoke.fixture.send(&json!({"op": "hover-overlay"}));
    proof = smoke.prepare("click", "button", Some(run_search.clone()));
    refused(&proof, &["E_POLICY_DENIED", "E_STALE_STATE"]);
    smoke.pass("hover overlay prevents confirmation or changes its exact vetted target");
    smoke.fixture.send(&json!({"op": "clear-overlay"}));

    // Cancellation: an out-of-band abort before dispatch, then in the middle of a drag.
    smoke.reopen();
    f = smoke.frame();
    let mut id = request_id();
    smoke.helper.write(&json!({"op": "cancel_input", "request_id": id}));
    let gesture = smoke.gesture_message(&id, &f, 200);
    result = smoke.helper.send(&gesture);
    refused(&result, &["E_CANCELLED"]);
    smoke.pass("out-of-band pre-abort prevents physical dispatch");

    smoke.reopen();
    f = smoke.frame();
    before = smoke.state();
    id = request_id();
    let gesture = smoke.gesture_message(&id, &f, 4000);
    smoke.helper.write(&gesture);
    assert!(smoke.wait_pressed(number(&before["input"]["downs"])), "driver must press before exercising mid-drag cancellation");
    smoke.helper.write(&json!({"op": "cancel_input", "request_id": id}));
    result = smoke.helper.next();
    pause(80);
    after = smoke.state();
    refused(&result, &["E_CANCELLED"]);
    assert!(number(&after["input"]["downs"]) > number(&before["input"]["downs"]));
    assert!(number(&after["input"]["ups"]) > number(&before["input"]["ups"]));
    assert_true(&result["may_have_executed"], "may_have_executed");
    smoke.pass("mid-drag cancellation releases pressed mouse before reply");

    // Token and proof expiry.
    smoke.reopen();
    f = smoke.frame();
    pause(5100);
    let button = smoke.state()["points"]["button"].clone();
    let stale_capture = smoke.helper.call(
        "prepare_input",
        merged(&smoke.owner, json!({"input_token": f["input_token"], "point": source_point(&button, &f), "action": "click"})),
    );
    refused(&stale_capture, &["E_STALE_STATE"]);
    smoke.pass("expired image input token refuses pointer movement");

    smoke.reopen();
    proof = smoke.prepare("click", "button", Some(run_search.clone()));
    success(&proof);
    before = smoke.state();
    pause(number(&proof["result"]["expires_in_ms"]) as u64 + 60);
    let expired = smoke.commit(&proof, json!({}));
    after = smoke.state();
    refused(&expired, &["E_STALE_STATE"]);
    assert_eq!(after["clicks"], before["clicks"]);
    smoke.pass("expired one-shot confirmation refuses dispatch");

    // EOF while a drag is active.
    smoke.reopen();
    f = smoke.frame();
    before = smoke.state();
    id = request_id();
    let gesture = smoke.gesture_message(&id, &f, 4000);
    smoke.helper.write(&gesture);
    assert!(smoke.wait_pressed(number(&before["input"]["downs"])));
    smoke.helper.close_input();
    let eof_result = smoke.helper.next();
    pause(60);
    after = smoke.state();
    refused(&eof_result, &["E_CANCELLED"]);
    assert!(number(&after["input"]["ups"]) > number(&before["input"]["ups"]));
    smoke.pass("stdin EOF releases an active drag before process exit");
    smoke.owner = Value::Null;

    // A helper killed in the middle of a drag is recovered by the fixed lease-guarded fallback.
    smoke.helper = smoke.spawn_helper();
    let killed_discover = smoke.helper.call("discover", json!({}));
    success(&killed_discover);
    let killed_target = killed_discover["result"]["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| truthy(&t["capture_only"]) && !truthy(&t["window"]["minimized"]) && contains(t, &s["points"]["button"]))
        .cloned()
        .expect("killed-helper target");
    smoke.chosen_id = killed_target["target_id"].clone();
    smoke.open_chosen();
    let (status, live) = release_input(&helper_executable());
    assert_eq!(status, 2);
    assert_eq!(live["released_input"], false);
    smoke.pass("fallback cannot acquire or release a live helper lease");
    f = smoke.frame();
    before = smoke.state();
    id = request_id();
    let gesture = smoke.gesture_message(&id, &f, 4000);
    smoke.helper.write(&gesture);
    assert!(smoke.wait_pressed(number(&before["input"]["downs"])));
    smoke.helper.kill();
    assert!(smoke.helper.wait_exit(Duration::from_secs(5)), "the helper must be gone");
    smoke.owner = Value::Null;
    let (status, released) = release_input(&helper_executable());
    pause(80);
    after = smoke.state();
    assert_eq!(status, 0);
    assert_eq!(released["released_input"], true);
    assert!(number(&after["input"]["ups"]) > number(&before["input"]["ups"]));
    smoke.pass("unexpected helper death is recovered by fixed lease-guarded button-up");

    // A journalled own key-down survives the forced death of its owner.
    smoke.fixture.send(&json!({"op": "focus-canvas"}));
    let mut key_probe = Peer::spawn(&build_path("adl-macos-recovery-probe"), &["--key0-down"], LONG_TIMEOUT, Stderr::Inherit);
    assert!(truthy(&key_probe.next()["owned_key0_down"]));
    for _ in 0..50 {
        if truthy(&smoke.state()["held"]["key0"]) {
            break;
        }
        pause(10);
    }
    assert!(truthy(&smoke.state()["held"]["key0"]));
    key_probe.kill();
    assert!(key_probe.wait_exit(Duration::from_secs(5)));
    let (status, released) = release_input(&helper_executable());
    pause(60);
    assert_eq!(status, 0);
    assert_eq!(released["released_input"], true);
    smoke.pass("journalled own key-down survives forced owner death and fixed key-up recovers it");
    assert_eq!(smoke.state()["held"]["key0"], false);
    println!("{0}/{0} real macOS synthetic interactive checks passed", smoke.checks.count());
}
