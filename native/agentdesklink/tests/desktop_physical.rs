//! Physical desktop input (`adl_prepare_input`, `adl_commit_input`,
//! `adl_gesture`) contract tests against the scripted fake helper. The fake
//! never sends keyboard or mouse input, takes no focus and captures no screen.
//! Interactive input exists on Windows and macOS only, so these tests are
//! Windows-only here.
//!
//! Each test names the Node.js test it replaces.
#![cfg(windows)]

mod support;

use serde_json::{Value, json};
use std::{
    thread,
    time::{Duration, Instant},
};
use support::{Client, Fake, error_code};

struct Rig {
    fake: Fake,
    client: Client,
    #[allow(dead_code)]
    dir: tempfile::TempDir,
}

fn surfaces() -> Value {
    json!([{"id":"canvas","region":{"x":0,"y":0,"width":2,"height":2},"kinds":["drag","swipe"]}])
}

fn rig_with(script: Value, interactive: Value) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path()).script(script);
    let config = fake.config(json!({
        "operationMode":"standard","visual":{"enabled":true},
        "controlsPath":fake.controls(),"interactive":interactive}));
    let client = Client::launch(Some(&config), dir.path(), Some(&fake));
    Rig { fake, client, dir }
}

fn fresh(script: Value) -> Rig {
    rig_with(script, json!({"enabled":true,"surfaces":surfaces()}))
}

impl Rig {
    fn open(&mut self, mode: &str) -> String {
        let target = self.client.first_target();
        let opened = self.client.open_desktop(&target, mode);
        opened["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{opened}"))
            .to_owned()
    }

    fn interactive(&mut self) -> (String, Value) {
        let session = self.open("interactive_desktop");
        let frame = self.capture(&session);
        (session, frame)
    }

    fn capture(&mut self, session: &str) -> Value {
        let frame = self
            .client
            .call("adl_capture", json!({"session_id":session}));
        assert_eq!(frame["ok"], true, "{frame}");
        frame
    }

    fn prepare(&mut self, session: &str, frame: &Value, action: &str, extra: Value) -> Value {
        let mut request = json!({"session_id":session,"frame_id":frame["frame_id"],
            "expected_revision":frame["revision"],"action":action,"point":{"x":1.0,"y":1.0}});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        self.client.call("adl_prepare_input", request)
    }

    fn commit(&mut self, session: &str, confirmation: &Value, value: Option<&str>) -> Value {
        let mut request = json!({"session_id":session,"confirmation_id":confirmation});
        if let Some(value) = value {
            request["value"] = json!(value);
        }
        self.client.call("adl_commit_input", request)
    }

    fn releases(&self) -> usize {
        self.fake
            .launches()
            .iter()
            .filter(|launch| launch["args"][0] == "--release-input")
            .count()
    }

    fn wait_releases(&self, count: usize) {
        let until = Instant::now() + Duration::from_secs(60);
        while self.releases() < count {
            assert!(Instant::now() < until, "the emergency release never ran");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn cancels(&self) -> Vec<Value> {
        self.fake.ops("cancel_input")
    }

    fn wait_cancel(&self) {
        self.fake.wait_request("cancel_input", 1);
    }

    /// True when the engine still accepts calls (it is quarantined while an
    /// emergency release is unconfirmed).
    fn serving(&mut self) -> bool {
        self.client.call("adl_capabilities", json!({}))["ok"] == true
    }

    fn settle_until_closed(&mut self, session: &str) {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let seen = self.client.observe(session);
            if seen["error"]["code"] == "E_TARGET_NOT_FOUND" {
                return;
            }
            assert!(Instant::now() < until, "the session stayed open: {seen}");
            thread::sleep(Duration::from_millis(25));
        }
    }
}

// Replaces physical-input-engine.test.ts: "prepare reports actual
// control/focus plus surrounding source crop, and hides native proof
// identity", "commit consumes only its own opaque proof once and forwards
// native identity internally"; desktop-physical.test.ts: "protected pixels
// retain private frame proof and prepare forwards intended exact target".
#[test]
fn prepare_then_commit_consumes_one_opaque_proof_and_hides_native_identity() {
    let mut rig = fresh(json!({}));
    let (session, frame) = rig.interactive();
    assert!(!frame.to_string().contains("native-token"), "{frame}");
    let prepared = rig.prepare(&session, &frame, "fill", json!({"include_image":true}));
    assert_eq!(prepared["ok"], true, "{prepared}");
    let confirmation = prepared["confirmation_id"].as_str().unwrap().to_owned();
    assert!(confirmation.starts_with("c_"));
    assert_eq!(prepared["target"]["role"], "textbox");
    assert_eq!(prepared["target"]["editable"], true);
    assert!(
        !prepared.to_string().contains("native-"),
        "native identity leaked: {prepared}"
    );
    assert!(
        prepared["image"]["frame_id"].is_string(),
        "the surrounding crop is returned"
    );
    let asked = rig.fake.ops("prepare_input");
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0]["input_token"]
            .as_str()
            .unwrap()
            .starts_with("native-token-")
    );
    assert_eq!(asked[0]["point"], json!({"x":1.0,"y":1.0}));
    assert_eq!(asked[0]["action"], "fill");
    assert!(asked[0].get("expected_target").is_none());
    assert_eq!(
        rig.fake.count("commit_input"),
        0,
        "prepare sends no click or text"
    );

    // Another session's confirmation id cannot be consumed here.
    let other = rig.open("interactive_desktop");
    let foreign = rig.client.call(
        "adl_commit_input",
        json!({"session_id":other,"confirmation_id":confirmation}),
    );
    assert!(foreign["ok"] != true, "{foreign}");
    assert_eq!(rig.fake.count("commit_input"), 0);

    let wire = rig.client.wire(
        "adl_commit_input",
        json!({"session_id":session,"confirmation_id":confirmation,"value":"テキスト"}),
    );
    assert_eq!(
        wire["result"]["content"][1]["mimeType"], "image/png",
        "{wire}"
    );
    let committed = Client::text(&wire);
    assert_eq!(committed["input"]["released_input"], true, "{committed}");
    assert_eq!(committed["input"]["verified"], "input_sequence_completed");
    let sent = rig.fake.ops("commit_input");
    assert_eq!(sent.len(), 1);
    assert_ne!(
        sent[0]["confirmation_id"],
        json!(confirmation),
        "the native id stays internal"
    );
    assert_eq!(sent[0]["value"], "テキスト");
    // The proof is spent.
    let again = rig.commit(&session, &json!(confirmation), Some("again"));
    assert!(again["ok"] != true, "{again}");
    assert_eq!(rig.fake.count("commit_input"), 1);
    // The frame returned by the commit is fresh and the revision moved on.
    assert_ne!(committed["frame_id"], frame["frame_id"]);
    assert!(committed["revision"].as_u64() > frame["revision"].as_u64());
}

// Replaces physical-input-engine.test.ts: "background sessions cannot prepare,
// commit, or perform physical desktop gestures"; desktop-physical.test.ts:
// "background_semantic never exposes physical methods even for an interactive
// target"; "interactive sessions require prepared physical writes while
// observation still works".
#[test]
fn background_sessions_have_no_physical_methods_and_interactive_ones_no_semantic_writes() {
    let mut rig = fresh(json!({}));
    let background = rig.open("background_semantic");
    let frame = rig
        .client
        .call("adl_capture", json!({"session_id":background}));
    assert!(frame.get("input_token").is_none() && !frame.to_string().contains("native-token"));
    let args = json!({"session_id":background,"frame_id":frame["frame_id"],
        "expected_revision":frame["revision"],"action":"click","point":{"x":1.0,"y":1.0}});
    assert_eq!(
        error_code(&rig.client.call("adl_prepare_input", args)),
        "E_UNSUPPORTED_ACTION"
    );
    let commit = rig.commit(&background, &json!("c_unknown"), None);
    assert_eq!(error_code(&commit), "E_UNSUPPORTED_ACTION");
    let gesture = rig.client.call(
        "adl_gesture",
        json!({"session_id":background,"frame_id":frame["frame_id"],
        "expected_revision":frame["revision"],"surface_id":"canvas","kind":"drag",
        "points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":1.0,"y":1.0,"t_ms":30}]}),
    );
    assert_eq!(error_code(&gesture), "E_UNSUPPORTED_ACTION");
    for op in ["prepare_input", "commit_input", "gesture"] {
        assert_eq!(rig.fake.count(op), 0, "{op}");
    }

    // An interactive session observes, but its only writes are prepared physical ones.
    let (interactive, _) = rig.interactive();
    let observed = rig.client.observe(&interactive);
    assert_eq!(observed["ok"], true, "{observed}");
    assert_eq!(observed["read_only"], true);
    let write = rig.client.call(
        "adl_act",
        json!({"action":"click","session_id":interactive,
        "expected_revision":observed["revision"],"element_id":"e_ok"}),
    );
    assert_eq!(error_code(&write), "E_POLICY_DENIED", "{write}");
    assert_eq!(rig.fake.count("act"), 0);
}

// Replaces physical-input-engine.test.ts: "interactive desktop is explicit,
// requires local opt-in/capability, and has one exclusive lease";
// desktop-physical.test.ts: "interactive_desktop needs config enable AND native
// per-target interactive_input AND capture", "discovery interactive_input and
// gesture_backends are optional with global fallback".
#[test]
fn interactive_mode_needs_the_local_opt_in_the_native_capability_and_pixels() {
    // allowPhysicalInput off: no tools, no interactive open, no helper open.
    let mut off = rig_with(json!({}), json!({"enabled":false,"surfaces":[]}));
    let tools = {
        let id = off.client.send("tools/list", json!({}));
        let reply = off.client.wait(id);
        reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    for name in ["adl_prepare_input", "adl_commit_input", "adl_gesture"] {
        assert!(
            !tools.contains(&name.to_owned()),
            "{name} must not be listed"
        );
    }
    let target = off.client.first_target();
    let denied = off.client.open_desktop(&target, "interactive_desktop");
    assert_eq!(error_code(&denied), "E_UNSUPPORTED_ACTION", "{denied}");
    assert_eq!(off.fake.count("open"), 0);
    drop(off);

    // Per-target interactive_input overrides the discovery-wide value, and the
    // discovery-wide value is the fallback.
    let mut targets = json!([
        {"target_id":"t_inherits","application_id":"fixture","label":"A"},
        {"target_id":"t_refused","application_id":"fixture","label":"B","interactive_input":false},
        {"target_id":"t_grants","application_id":"fixture","label":"C","interactive_input":true,"gesture_backends":["touch_swipe"]},
    ]);
    let window = json!({"bounds":{"x":0.0,"y":0.0,"width":10.0,"height":10.0,
        "coordinate_space":"desktop_physical_pixels"},"display_ids":[],"minimized":false});
    for target in targets.as_array_mut().unwrap() {
        target["window"] = window.clone();
    }
    let mut rig = fresh(json!({"targets":targets}));
    let listed = rig.client.call("adl_targets", json!({"surface":"desktop"}));
    let flags: Vec<_> = listed["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["target_id"].as_str().unwrap(),
                row["interactive_input"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        flags,
        [
            ("t_inherits", true),
            ("t_refused", false),
            ("t_grants", true)
        ]
    );
    let refused = rig.client.open_desktop("t_refused", "interactive_desktop");
    assert_eq!(error_code(&refused), "E_UNSUPPORTED_ACTION");
    assert_eq!(rig.fake.count("open"), 0);
    let granted = rig.client.open_desktop("t_grants", "interactive_desktop");
    assert_eq!(granted["mode"], "interactive_desktop", "{granted}");
    assert!(
        granted["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("prepare_input"))
    );
    assert_eq!(rig.fake.ops("open")[0]["mode"], "interactive_desktop");
    drop(rig);

    // A helper that does not advertise the capture or interactive capability
    // exposes no interactive target.
    let mut rig = fresh(json!({"discover":{"visual_capture":false}}));
    let listed = rig.client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(listed["targets"][0]["interactive_input"], false, "{listed}");
    assert_eq!(listed["targets"][0]["visual_capture"], false);
    let target = rig.client.first_target();
    assert_eq!(
        error_code(&rig.client.open_desktop(&target, "interactive_desktop")),
        "E_UNSUPPORTED_ACTION"
    );
}

// Replaces desktop-physical.test.ts: "trusted region/kind/backend and missing
// frame proof reject before native input" for the policy that must hold at
// startup: interactive input needs pixels, a controls file and the standard tier.
#[test]
fn an_inconsistent_interactive_policy_prevents_the_server_from_starting() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path());
    let surfaces = surfaces();
    let cases = [
        (
            "no pixels",
            json!({"operationMode":"standard","controlsPath":fake.controls(),"interactive":{"enabled":true,"surfaces":surfaces}}),
        ),
        (
            "no controls",
            json!({"operationMode":"standard","visual":{"enabled":true},"interactive":{"enabled":true,"surfaces":surfaces}}),
        ),
        (
            "read only",
            json!({"operationMode":"read_only","visual":{"enabled":true},"controlsPath":fake.controls(),"interactive":{"enabled":true,"surfaces":surfaces}}),
        ),
        (
            "lifecycle",
            json!({"operationMode":"standard","visual":{"enabled":true},"controlsPath":fake.controls(),"lifecycle":{"enabled":true},"interactive":{"enabled":true,"surfaces":surfaces}}),
        ),
        (
            "surface outside any frame",
            json!({"operationMode":"standard","visual":{"enabled":true},"controlsPath":fake.controls(),"interactive":{"enabled":true,"surfaces":[{"id":"x","region":{"x":4000,"y":0,"width":200,"height":10},"kinds":["drag"]}]}}),
        ),
        (
            "duplicate surface ids",
            json!({"operationMode":"standard","visual":{"enabled":true},"controlsPath":fake.controls(),"interactive":{"enabled":true,"surfaces":[surfaces[0].clone(), surfaces[0].clone()]}}),
        ),
    ];
    for (name, desktop) in cases {
        let config = fake.config(desktop);
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_agentdesklink"))
            .arg("--config")
            .arg(&config)
            .current_dir(dir.path())
            .env("PATH", "")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "{name} must be rejected at startup");
    }
    assert!(fake.launches().is_empty());
}

// Replaces physical-input-engine.test.ts: "password and consequential
// confirmed targets remain forbidden for physical click/fill".
#[test]
fn consequential_and_private_targets_never_receive_a_physical_confirmation() {
    let targets = [
        ("Delete account", "button", "E_POLICY_DENIED"),
        ("Submit order", "button", "E_POLICY_DENIED"),
        ("Send", "button", "E_POLICY_DENIED"),
        ("me@example.test", "textbox", "E_PRIVACY_BLOCKED"),
        ("Phone 090-1234-5678", "textbox", "E_PRIVACY_BLOCKED"),
    ];
    for (name, role, code) in targets {
        let mut rig = fresh(json!({"input_target":{"name":name,"role":role,"editable":true}}));
        let (session, frame) = rig.interactive();
        let refused = rig.prepare(&session, &frame, "click", json!({}));
        assert_eq!(error_code(&refused), code, "{name}: {refused}");
        assert!(
            !refused.to_string().contains(name),
            "the protected name must not be echoed: {refused}"
        );
        // No confirmation exists, so nothing can ever be committed.
        let guess = rig.commit(&session, &json!("c_guess"), None);
        assert!(guess["ok"] != true);
        assert_eq!(rig.fake.count("commit_input"), 0, "{name}");
        // The session is ordinary and stays usable.
        assert_eq!(rig.client.observe(&session)["ok"], true, "{name}");
    }
}

// Replaces physical-input-engine.test.ts: "click values, missing fill values and
// control characters cannot dispatch physical input", "plain physical fill is
// bounded by UTF8 bytes, not only string length", "failed input commit is
// one-shot even when native preflight rejected before dispatch".
#[test]
fn invalid_payloads_never_dispatch_and_every_failed_commit_is_one_shot() {
    let long = "あ".repeat(1366); // 4098 UTF-8 bytes, 1366 characters
    let fills: Vec<(&str, &str, Option<String>)> = vec![
        ("click", "click with a value", Some("x".into())),
        ("fill", "fill without a value", None),
        ("fill", "control character", Some("line\nbreak".into())),
        ("fill", "line separator", Some("a\u{2028}b".into())),
        ("fill", "too many UTF-8 bytes", Some(long)),
    ];
    let mut rig = fresh(json!({}));
    let (session, mut frame) = rig.interactive();
    for (action, name, value) in fills {
        let prepared = rig.prepare(&session, &frame, action, json!({}));
        assert_eq!(prepared["ok"], true, "{name}: {prepared}");
        let confirmation = prepared["confirmation_id"].clone();
        let rejected = rig.commit(&session, &confirmation, value.as_deref());
        assert_eq!(
            error_code(&rejected),
            "E_INVALID_ARGUMENT",
            "{name}: {rejected}"
        );
        // The rejected commit consumed the proof: a corrected retry cannot reuse it.
        let retry = rig.commit(&session, &confirmation, (action == "fill").then_some("ok"));
        assert!(retry["ok"] != true, "{name}: {retry}");
        assert_eq!(rig.fake.count("commit_input"), 0, "{name}");
        frame = rig.capture(&session);
    }
    // A valid fill still works afterwards, and keeps a 4096-byte value intact.
    let prepared = rig.prepare(&session, &frame, "fill", json!({}));
    let value = "a".repeat(4096);
    let done = rig.commit(&session, &prepared["confirmation_id"], Some(&value));
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(rig.fake.ops("commit_input")[0]["value"], json!(value));
}

// Replaces physical-input-engine.test.ts: "revision changes invalidate prepared
// intent before native input and preserve the ordinary session", "expired proof
// never dispatches physical input even while the session remains valid",
// "confirmation expiry is rechecked ... immediately before dispatch", "new
// preparation and physical gesture invalidate earlier confirmations".
#[test]
fn revision_expiry_and_newer_intent_invalidate_a_prepared_confirmation() {
    let mut rig = fresh(json!({"ops":{"prepare_input":[{},{},{},{"merge":{"expires_in_ms":60}}]}}));
    let (session, frame) = rig.interactive();

    // A native revision change before commit.
    let prepared = rig.prepare(&session, &frame, "click", json!({}));
    rig.fake.update(json!({"force_revision":9}));
    let stale = rig.commit(&session, &prepared["confirmation_id"], None);
    assert_eq!(error_code(&stale), "E_STALE_STATE", "{stale}");
    assert_eq!(rig.fake.count("commit_input"), 0);
    // The ordinary session survives and can capture and prepare again.
    assert_eq!(rig.client.observe(&session)["ok"], true);
    rig.fake.update(json!({"force_revision":null}));
    let frame = rig.capture(&session);

    // A newer preparation replaces the earlier confirmation.
    let first = rig.prepare(&session, &frame, "click", json!({}));
    let second = rig.prepare(&session, &frame, "click", json!({}));
    assert_ne!(first["confirmation_id"], second["confirmation_id"]);
    let old = rig.commit(&session, &first["confirmation_id"], None);
    assert!(old["ok"] != true, "{old}");
    assert_eq!(rig.fake.count("commit_input"), 0);

    // A physical gesture also invalidates what was prepared before it.
    let gesture = rig.client.call(
        "adl_gesture",
        json!({"session_id":session,"frame_id":frame["frame_id"],
        "expected_revision":frame["revision"],"surface_id":"canvas","kind":"drag",
        "points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":1.0,"y":1.0,"t_ms":30}]}),
    );
    assert_eq!(gesture["ok"], true, "{gesture}");
    let after = rig.commit(&session, &second["confirmation_id"], None);
    assert!(after["ok"] != true, "{after}");
    assert_eq!(rig.fake.count("commit_input"), 0);

    // Expiry: a proof that is still queued after its lifetime never dispatches.
    let frame = rig.capture(&session);
    let short = rig.prepare(&session, &frame, "click", json!({}));
    assert_eq!(short["ok"], true, "{short}");
    thread::sleep(Duration::from_millis(400));
    let expired = rig.commit(&session, &short["confirmation_id"], None);
    assert_eq!(error_code(&expired), "E_STALE_STATE", "{expired}");
    assert_eq!(rig.fake.count("commit_input"), 0);
    assert_eq!(rig.client.observe(&session)["ok"], true);
}

// Replaces physical-input-engine.test.ts: "prepare rejects historical/latest
// mismatches and wrong revision before native pointer inspection";
// desktop-physical.test.ts: "trusted region/kind/backend and missing frame
// proof reject before native input".
#[test]
fn prepare_rejects_unknown_old_or_mismatched_frames_before_the_pointer_moves() {
    let mut rig = fresh(json!({}));
    let (session, first) = rig.interactive();
    let second = rig.capture(&session);
    let ask = |rig: &mut Rig, frame: &Value, edit: &dyn Fn(&mut Value)| {
        let mut request = json!({"session_id":session,"frame_id":frame["frame_id"],
            "expected_revision":frame["revision"],"action":"click","point":{"x":1.0,"y":1.0}});
        edit(&mut request);
        rig.client.call("adl_prepare_input", request)
    };
    // A historical frame is not the latest one.
    let old = ask(&mut rig, &first, &|_| {});
    assert_eq!(error_code(&old), "E_STALE_STATE", "{old}");
    // A wrong revision.
    let wrong = ask(&mut rig, &second, &|r| {
        r["expected_revision"] = json!(second["revision"].as_u64().unwrap() + 1)
    });
    assert_eq!(error_code(&wrong), "E_STALE_STATE", "{wrong}");
    // A point outside the frame (the capture is 2x2 pixels).
    let outside = ask(&mut rig, &second, &|r| {
        r["point"] = json!({"x":2.0,"y":1.0})
    });
    assert_eq!(error_code(&outside), "E_STALE_STATE", "{outside}");
    // Arguments that are not valid at all.
    let invalid = ask(&mut rig, &second, &|r| {
        r["point"] = json!({"x":-1.0,"y":1.0})
    });
    assert_eq!(error_code(&invalid), "E_INVALID_ARGUMENT", "{invalid}");
    let unknown = ask(&mut rig, &second, &|r| r["frame_id"] = json!("f_unknown"));
    assert!(unknown["ok"] != true, "{unknown}");
    let target = ask(&mut rig, &second, &|r| r["expected_target"] = json!({}));
    assert_eq!(error_code(&target), "E_INVALID_ARGUMENT", "{target}");
    assert_eq!(
        rig.fake.count("prepare_input"),
        0,
        "no pointer inspection may happen"
    );
    // The newest frame still works.
    assert_eq!(
        rig.prepare(&session, &second, "click", json!({}))["ok"],
        true
    );
    assert_eq!(rig.fake.count("prepare_input"), 1);
}

// Replaces physical-input-engine.test.ts: "ordinary expected-target mismatch
// preserves session and sends no commit".
#[test]
fn an_expected_target_mismatch_keeps_the_session_and_sends_no_commit() {
    let mut rig = fresh(json!({}));
    let (session, frame) = rig.interactive();
    let mismatch = rig.prepare(
        &session,
        &frame,
        "click",
        json!({"expected_target":{"name":"Something else"}}),
    );
    assert_eq!(error_code(&mismatch), "E_TARGET_NOT_FOUND", "{mismatch}");
    assert_eq!(rig.fake.count("commit_input"), 0);
    assert_eq!(rig.fake.launches().len(), 1);
    assert_eq!(rig.client.observe(&session)["ok"], true);
    let ok = rig.prepare(
        &session,
        &frame,
        "click",
        json!({"expected_target":{"role":"button","name":"OK"}}),
    );
    assert_eq!(ok["ok"], true, "{ok}");
    // The helper was asked for exactly what the caller expected.
    assert_eq!(
        rig.fake.ops("prepare_input")[1]["expected_target"],
        json!({"role":"button","name":"OK"})
    );
}

// Replaces desktop-physical.test.ts: "${platform}: unfocused fill is a valid
// prepare observation"; physical-input-engine.test.ts: "fill preparation may be
// unfocused while still requiring an enabled editable target".
#[test]
fn a_fill_may_be_prepared_unfocused_but_needs_an_enabled_editable_target() {
    let cases = [
        (json!({"focused":false}), true),
        (json!({"editable":false}), false),
        (json!({"enabled":false}), false),
    ];
    for (target, accepted) in cases {
        let mut rig = fresh(json!({"input_target":target.clone()}));
        let (session, frame) = rig.interactive();
        let prepared = rig.prepare(&session, &frame, "fill", json!({}));
        if accepted {
            assert_eq!(prepared["ok"], true, "{target}: {prepared}");
            assert_eq!(prepared["target"]["focused"], false);
        } else {
            // A helper that returns an unusable target is a protocol violation:
            // fail closed and stop it.
            assert_eq!(
                error_code(&prepared),
                "E_WRITE_UNCERTAIN",
                "{target}: {prepared}"
            );
            assert_eq!(rig.fake.count("commit_input"), 0);
        }
    }
}

// Replaces physical-input-engine.test.ts: "failed prepared image leaves no
// usable confirmation and preserves a retryable session".
#[test]
fn a_failed_confirmation_image_leaves_no_confirmation_and_a_retryable_session() {
    let mut rig = fresh(json!({"ops":{"capture":[{}, {"error":{"code":"E_INTERNAL"}}]}}));
    let (session, frame) = rig.interactive();
    let failed = rig.prepare(&session, &frame, "click", json!({"include_image":true}));
    assert_eq!(error_code(&failed), "E_INTERNAL", "{failed}");
    // Nothing the helper prepared can be committed.
    let guess = rig.commit(&session, &json!("c_whatever"), None);
    assert!(guess["ok"] != true);
    assert_eq!(rig.fake.count("commit_input"), 0);
    // The session is retryable with a fresh frame.
    let frame = rig.capture(&session);
    let retry = rig.prepare(&session, &frame, "click", json!({"include_image":true}));
    assert_eq!(retry["ok"], true, "{retry}");
}

// Replaces physical-input-engine.test.ts: "cancelled preparation reports that
// physical pointer movement may already have occurred";
// native-cancel-contract.test.ts: "physical cancellation sends one matching
// control, waits for release ack and preserves helper".
#[test]
fn cancelling_a_preparation_sends_one_exact_cancel_and_keeps_the_helper() {
    let mut rig = fresh(
        json!({"ops":{"prepare_input":[{"delay_ms":30000,"until_cancel":true,
        "on_cancel":{"error":{"code":"E_CANCELLED","may_have_executed":true}}}]}}),
    );
    let (session, frame) = rig.interactive();
    let call = rig.client.send_call("adl_prepare_input", json!({"session_id":session,
        "frame_id":frame["frame_id"],"expected_revision":frame["revision"],"action":"click","point":{"x":1.0,"y":1.0}}));
    let request = rig.fake.wait_request("prepare_input", 1).remove(0);
    rig.client.cancel(call);
    rig.wait_cancel();
    // The next call queues behind the cancelled one, so it sees the helper as the
    // cancellation left it: kept, not stopped.
    let again = rig.client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(again["ok"], true, "{again} {:?}", rig.fake.events());
    // Exactly one control, naming the request that was cancelled.
    thread::sleep(Duration::from_millis(150));
    let cancels = rig.cancels();
    assert_eq!(cancels.len(), 1, "{cancels:?}");
    assert_eq!(cancels[0]["request_id"], request["request_id"]);
    let raw = rig
        .fake
        .requests()
        .into_iter()
        .filter(|r| r["op"] == "cancel_input")
        .collect::<Vec<_>>();
    assert_eq!(
        raw,
        [json!({"op":"cancel_input","request_id":request["request_id"]})]
    );
    // The pointer may have moved, so the session is closed; the helper is kept.
    rig.settle_until_closed(&session);
    assert_eq!(rig.fake.launches().len(), 1);
    assert_eq!(rig.releases(), 0);
    assert_eq!(rig.fake.count("commit_input"), 0);
}

// Replaces native-cancel-contract.test.ts: "aborting a queued call does not
// cancel somebody else's pending physical request".
#[test]
fn aborting_a_queued_call_does_not_cancel_somebody_elses_pending_physical_request() {
    let mut rig = fresh(json!({"ops":{"commit_input":[{"delay_ms":1200}]}}));
    let (first, frame) = rig.interactive();
    let (second, other) = rig.interactive();
    let prepared = rig.prepare(&first, &frame, "click", json!({}));
    let running = rig.client.send_call(
        "adl_commit_input",
        json!({"session_id":first,"confirmation_id":prepared["confirmation_id"]}),
    );
    rig.fake.wait_request("commit_input", 1);
    // A second physical call queues behind the running one and is then abandoned.
    let queued = rig.client.send_call(
        "adl_prepare_input",
        json!({"session_id":second,
        "frame_id":other["frame_id"],"expected_revision":other["revision"],
        "action":"click","point":{"x":1.0,"y":1.0}}),
    );
    thread::sleep(Duration::from_millis(200));
    rig.client.cancel(queued);
    let done = Client::text(&rig.client.wait(running));
    assert_eq!(done["ok"], true, "{done}");
    assert!(
        rig.cancels().is_empty(),
        "the running request must not be cancelled: {:?}",
        rig.cancels()
    );
    assert_eq!(
        rig.fake.count("prepare_input"),
        1,
        "the abandoned call never reached the helper"
    );
    assert_eq!(rig.releases(), 0);
    assert!(rig.serving());
}

// Replaces native-cancel-contract.test.ts: "unacknowledged physical
// cancellation terminates helper and waits for one emergency release" and
// "native release failure waits for emergency release acknowledgement before
// physical error rejection"; desktop-physical.test.ts: "an unacknowledged
// emergency release is never treated as released".
#[test]
fn an_unacknowledged_cancellation_stops_the_helper_and_waits_for_one_emergency_release() {
    for receipt in ["ok", "none", "false", "raw"] {
        let mut script =
            json!({"ops":{"commit_input":[{"hang":true}]},"release":{"receipt":receipt}});
        if receipt == "raw" {
            script["release"]["raw"] = json!("{\"released_input\":true,\"released_input\":true}");
        }
        let mut rig = fresh(script);
        let (session, frame) = rig.interactive();
        let prepared = rig.prepare(&session, &frame, "click", json!({}));
        let call = rig.client.send_call(
            "adl_commit_input",
            json!({"session_id":session,"confirmation_id":prepared["confirmation_id"]}),
        );
        rig.fake.wait_request("commit_input", 1);
        rig.client.cancel(call);
        rig.wait_cancel();
        rig.wait_releases(1);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            rig.releases(),
            1,
            "{receipt}: exactly one emergency release"
        );
        assert_eq!(rig.cancels().len(), 1, "{receipt}");
        assert_eq!(rig.fake.count("commit_input"), 1, "{receipt}");
        let serving = rig.serving();
        // Only an explicit, well-formed acknowledgement counts as released.
        assert_eq!(serving, receipt == "ok", "{receipt}");
        if receipt != "ok" {
            let blocked = rig.client.call("adl_targets", json!({}));
            assert_eq!(error_code(&blocked), "E_CANCELLED", "{receipt}: {blocked}");
        }
    }
}

// Replaces physical-input-engine.test.ts: "late cancellation after commit
// dispatch reports uncertainty, closes session and suppresses late frame
// retention"; native-cancel-contract.test.ts: "native release failure waits for
// emergency release acknowledgement before physical error rejection".
#[test]
fn a_late_cancellation_after_dispatch_closes_the_session_and_waits_for_release() {
    let mut rig = fresh(
        json!({"ops":{"commit_input":[{"delay_ms":30000,"until_cancel":true,
        "on_cancel":{"error":{"code":"E_CANCELLED","may_have_executed":true}}}]}}),
    );
    let (session, frame) = rig.interactive();
    let prepared = rig.prepare(&session, &frame, "click", json!({}));
    let call = rig.client.send_call(
        "adl_commit_input",
        json!({"session_id":session,"confirmation_id":prepared["confirmation_id"]}),
    );
    rig.fake.wait_request("commit_input", 1);
    rig.client.cancel(call);
    rig.wait_cancel();
    rig.wait_releases(1);
    rig.settle_until_closed(&session);
    assert_eq!(rig.releases(), 1);
    assert_eq!(
        rig.fake.count("commit_input"),
        1,
        "the click is never repeated"
    );
    assert!(
        rig.serving(),
        "the acknowledged release lifts the quarantine"
    );
    // No frame of the dispatched input survives.
    let late = rig
        .client
        .call("adl_capture", json!({"session_id":session}));
    assert_eq!(error_code(&late), "E_TARGET_NOT_FOUND", "{late}");
}

// Replaces physical-input-engine.test.ts: "failure to capture after completed
// physical input reports partial execution and invalidates session",
// visual-lifecycle.test.ts: "failed post-gesture image reports partial
// execution and invalidates retained frames".
#[test]
fn a_capture_failure_after_completed_input_reports_partial_execution() {
    for gesture in [false, true] {
        let mut rig = fresh(json!({"ops":{"capture":[{}, {"error":{"code":"E_INTERNAL"}}]}}));
        let (session, frame) = rig.interactive();
        let failed = if gesture {
            rig.client.call(
                "adl_gesture",
                json!({"session_id":session,"frame_id":frame["frame_id"],
                "expected_revision":frame["revision"],"surface_id":"canvas","kind":"drag",
                "points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":1.0,"y":1.0,"t_ms":30}]}),
            )
        } else {
            let prepared = rig.prepare(&session, &frame, "click", json!({}));
            rig.commit(&session, &prepared["confirmation_id"], None)
        };
        assert_eq!(
            error_code(&failed),
            "E_WRITE_UNCERTAIN",
            "gesture={gesture}: {failed}"
        );
        assert_eq!(
            rig.fake
                .count(if gesture { "gesture" } else { "commit_input" }),
            1
        );
        assert_eq!(
            error_code(
                &rig.client
                    .call("adl_capture", json!({"session_id":session}))
            ),
            "E_TARGET_NOT_FOUND"
        );
        assert_eq!(
            error_code(&rig.client.call(
                "adl_capture",
                json!({"session_id":session,"frame_id":frame["frame_id"]})
            )),
            "E_TARGET_NOT_FOUND"
        );
    }
}

// Replaces desktop-physical.test.ts: "invalid prepare replies fail closed and
// still await emergency release", "malformed gesture completion fails closed
// and awaits the fixed --release-input acknowledgement", "malformed commit
// completion fails closed and awaits the fixed --release-input
// acknowledgement"; native-cancel-contract.test.ts: "unexpected helper exit
// waits for fixed emergency release helper before rejecting physical call".
#[test]
fn malformed_completions_and_helper_exit_fail_closed_and_await_the_emergency_release() {
    let bad_commit =
        json!({"released_input":false,"verified":"input_sequence_completed","action":"click"});
    let bad_gesture = json!({"released_input":true,"verified":"input_sequence_completed",
        "kind":"drag","points_executed":1,"backend":"mouse_drag"});
    let scenarios: Vec<(&str, &str, Value)> = vec![
        ("commit_input", "commit", json!({"result":bad_commit})),
        ("commit_input", "commit", json!({"raw":"not json"})),
        ("commit_input", "commit", json!({"exit":true})),
        (
            "commit_input",
            "commit",
            json!({"request_id":"some-other-request"}),
        ),
        ("gesture", "gesture", json!({"result":bad_gesture})),
        ("gesture", "gesture", json!({"exit":true})),
    ];
    for (op, kind, step) in scenarios {
        for receipt in ["ok", "none"] {
            let mut rig = fresh(json!({"ops":{(op):[step.clone()]},"release":{"receipt":receipt}}));
            let (session, frame) = rig.interactive();
            let failed = if kind == "gesture" {
                rig.client.call(
                    "adl_gesture",
                    json!({"session_id":session,"frame_id":frame["frame_id"],
                    "expected_revision":frame["revision"],"surface_id":"canvas","kind":"drag",
                    "points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":1.0,"y":1.0,"t_ms":30}]}),
                )
            } else {
                let prepared = rig.prepare(&session, &frame, "click", json!({}));
                rig.commit(&session, &prepared["confirmation_id"], None)
            };
            assert_eq!(
                error_code(&failed),
                "E_WRITE_UNCERTAIN",
                "{step} {receipt}: {failed}"
            );
            // The reply is only returned once the fixed emergency release has run.
            assert_eq!(rig.releases(), 1, "{step} {receipt}");
            assert_eq!(rig.fake.count(op), 1);
            assert_eq!(rig.serving(), receipt == "ok", "{step} {receipt}");
        }
    }
}

// Replaces desktop-physical.test.ts: "invalid prepare replies fail closed and
// still await emergency release" (the prepare half: a malformed preparation
// reply stops the helper and nothing can be committed).
#[test]
fn a_malformed_preparation_reply_stops_the_helper_and_confirms_nothing() {
    let broken = [
        json!({"merge":{"pointer_on_target":false}}),
        json!({"merge":{"expires_in_ms":0}}),
        json!({"merge":{"expires_in_ms":30001}}),
        json!({"merge":{"action":"fill"}}),
        json!({"merge":{"confirmation_id":""}}),
        json!({"merge":{"unexpected":true}}),
        json!({"merge":{"target":{"name":null}}}),
    ];
    for step in broken {
        let mut rig = fresh(json!({"ops":{"prepare_input":[step.clone()]}}));
        let (session, frame) = rig.interactive();
        let failed = rig.prepare(&session, &frame, "click", json!({}));
        assert_eq!(error_code(&failed), "E_WRITE_UNCERTAIN", "{step}: {failed}");
        assert_eq!(rig.fake.count("commit_input"), 0);
        let stopped = rig.client.call("adl_targets", json!({"surface":"desktop"}));
        assert_eq!(
            error_code(&stopped),
            "E_BACKEND_UNAVAILABLE",
            "{step}: {stopped}"
        );
        assert_eq!(rig.fake.launches().len(), 1, "{step}");
    }
}

// Replaces desktop-physical.test.ts: "gesture forwards original source points,
// capture token and native revision without desktop transform", "mouse_drag,
// scroll_swipe and touch_swipe are distinct advertised backends", "trusted
// region/kind/backend ... reject before native input".
#[test]
fn gestures_forward_the_original_points_token_and_revision_to_the_configured_backend() {
    let swipe = |frame: &Value, session: &str, extra: Value| {
        let mut request = json!({"session_id":session,"frame_id":frame["frame_id"],
            "expected_revision":frame["revision"],"surface_id":"canvas","kind":"swipe",
            "points":[{"x":0.0,"y":0.5,"t_ms":0},{"x":1.5,"y":1.5,"t_ms":40}]});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        request
    };
    let mut rig = fresh(json!({}));
    let (session, frame) = rig.interactive();
    let points = json!([{"x":0.0,"y":0.5,"t_ms":0},{"x":1.5,"y":1.5,"t_ms":40}]);
    let done = rig.client.call(
        "adl_gesture",
        swipe(&frame, &session, json!({"kind":"drag"})),
    );
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["gesture"]["input_backend"], "mouse_drag", "{done}");
    let sent = rig.fake.ops("gesture").remove(0);
    assert_eq!(
        sent["points"], points,
        "points are forwarded in source pixels, untransformed"
    );
    assert_eq!(
        sent["expected_revision"], 1,
        "the native revision, not the session revision"
    );
    assert!(
        sent["input_token"]
            .as_str()
            .unwrap()
            .starts_with("native-token-")
    );
    assert_eq!(sent["surface_id"], "canvas");
    assert_eq!(sent["kind"], "drag");
    assert!(sent.get("swipe_backend").is_none());
    assert!(!done.to_string().contains("native-token"));

    // The default swipe backend is scroll; a different one is not allowed.
    let frame = rig.capture(&session);
    let scroll = rig
        .client
        .call("adl_gesture", swipe(&frame, &session, json!({})));
    assert_eq!(scroll["ok"], true, "{scroll}");
    assert_eq!(scroll["gesture"]["input_backend"], "scroll_swipe");
    assert_eq!(rig.fake.ops("gesture")[1]["swipe_backend"], "scroll");
    let frame = rig.capture(&session);
    let touch = rig.client.call(
        "adl_gesture",
        swipe(&frame, &session, json!({"swipe_backend":"touch"})),
    );
    assert_eq!(error_code(&touch), "E_UNSUPPORTED_ACTION", "{touch}");

    // Surfaces, kinds, regions and timing are checked before the helper sees them.
    let refusals = [
        (json!({"surface_id":"elsewhere"}), "E_APPROVAL_REQUIRED"),
        (
            json!({"points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":2.0,"y":1.0,"t_ms":40}]}),
            "E_POLICY_DENIED",
        ),
        (
            json!({"points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":1.0,"y":1.0,"t_ms":0}]}),
            "E_INVALID_ARGUMENT",
        ),
        (
            json!({"points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":0.0,"y":0.0,"t_ms":30}]}),
            "E_INVALID_ARGUMENT",
        ),
        (json!({"expected_revision":99}), "E_STALE_STATE"),
    ];
    let before = rig.fake.count("gesture");
    for (extra, code) in refusals {
        let frame = rig.capture(&session);
        let reply = rig
            .client
            .call("adl_gesture", swipe(&frame, &session, extra.clone()));
        assert_eq!(error_code(&reply), code, "{extra}: {reply}");
    }
    assert_eq!(rig.fake.count("gesture"), before);

    // A backend the helper does not advertise is unavailable even if configured.
    let mut limited = rig_with(
        json!({"gesture_backends":["scroll_swipe"]}),
        json!({"enabled":true,"surfaces":surfaces()}),
    );
    let (session, frame) = limited.interactive();
    let drag = limited.client.call(
        "adl_gesture",
        swipe(&frame, &session, json!({"kind":"drag"})),
    );
    assert_eq!(error_code(&drag), "E_UNSUPPORTED_ACTION", "{drag}");
    assert_eq!(limited.fake.count("gesture"), 0);
}

// Replaces visual-lifecycle.test.ts: "gesture aborted after adapter dispatch
// preserves partial execution uncertainty".
#[test]
fn a_gesture_aborted_after_dispatch_reports_uncertainty_and_closes_the_session() {
    let mut rig = fresh(
        json!({"ops":{"gesture":[{"delay_ms":30000,"until_cancel":true,
        "on_cancel":{"error":{"code":"E_CANCELLED","may_have_executed":true}}}]}}),
    );
    let (session, frame) = rig.interactive();
    let call = rig.client.send_call(
        "adl_gesture",
        json!({"session_id":session,"frame_id":frame["frame_id"],
        "expected_revision":frame["revision"],"surface_id":"canvas","kind":"drag",
        "points":[{"x":0.0,"y":0.0,"t_ms":0},{"x":1.0,"y":1.0,"t_ms":30}]}),
    );
    rig.fake.wait_request("gesture", 1);
    rig.client.cancel(call);
    rig.wait_cancel();
    rig.wait_releases(1);
    rig.settle_until_closed(&session);
    assert_eq!(rig.fake.count("gesture"), 1);
    assert!(rig.serving());
}
