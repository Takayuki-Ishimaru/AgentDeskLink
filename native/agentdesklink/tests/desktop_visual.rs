//! Desktop visual capture (`adl_capture`, `adl_record`) contract tests against
//! the scripted fake helper. The fake returns a fixed 2x2 PNG and captures
//! nothing from the real screen. Desktop pixels exist on Windows and macOS only,
//! so these tests are Windows-only here.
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

fn launch(script: Value, visual: Value) -> (tempfile::TempDir, Fake, Client) {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path()).script(script);
    let mut desktop = json!({"operationMode":"read_only"});
    if !visual.is_null() {
        desktop["visual"] = visual;
    }
    let config = fake.config(desktop);
    let client = Client::launch(Some(&config), dir.path(), Some(&fake));
    (dir, fake, client)
}

fn enabled() -> Value {
    json!({"enabled":true})
}

fn png(wire: &Value) -> String {
    assert_eq!(
        wire["result"]["content"][1]["mimeType"], "image/png",
        "{wire}"
    );
    wire["result"]["content"][1]["data"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn args(fake: &Fake) -> Vec<String> {
    fake.launches()[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap().to_owned())
        .collect()
}

// Replaces desktop-visual.test.ts: "${platform}: desktop pixels are
// default-off"; visual-engine.test.ts: "visual capture is denied by default and
// when disabled before adapter capture".
#[test]
fn desktop_pixels_are_off_by_default_and_never_reach_the_helper() {
    let (_dir, fake, mut client) = launch(json!({}), Value::Null);
    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(
        capabilities["adapters"]["desktop"]["visual_capture"], false,
        "{capabilities}"
    );
    let listed = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(listed["targets"][0]["visual_capture"], false);
    let session = client.open_session();
    let wire = client.wire("adl_capture", json!({"session_id":session}));
    assert_eq!(
        wire["error"]["code"], -32602,
        "the capture tool is not listed: {wire}"
    );
    assert!(!args(&fake).contains(&"--visual-enabled".to_owned()));
    assert_eq!(fake.count("capture"), 0);

    // Enabled but explicitly switched off in the configuration is the same.
    let (_dir, fake, mut client) = launch(json!({}), json!({"enabled":false}));
    let session = client.open_session();
    let wire = client.wire("adl_capture", json!({"session_id":session}));
    assert_eq!(wire["error"]["code"], -32602, "{wire}");
    assert_eq!(fake.count("capture"), 0);
}

// Replaces desktop-visual.test.ts: "${platform}: native opt-in captures bounded
// PNG with exact metadata"; visual-engine.test.ts: "full frame and historical
// crop share source pixels without recapture", "overview rendering obeys
// requested image dimensions and pixel limit", "malformed visual requests fail
// before capture and preserve session", "visual frame handles are session
// scoped and invalidated by close".
#[test]
fn opt_in_capture_returns_a_png_with_exact_metadata_and_crops_without_recapturing() {
    let (_dir, fake, mut client) = launch(json!({}), enabled());
    let listed = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(listed["targets"][0]["visual_capture"], true, "{listed}");
    assert!(args(&fake).contains(&"--visual-enabled".to_owned()));
    let session = client.open_session();
    let wire = client.wire("adl_capture", json!({"session_id":session}));
    let capture = Client::text(&wire);
    assert!(!png(&wire).is_empty());
    assert_eq!(capture["ok"], true, "{capture}");
    assert_eq!(capture["media_type"], "image/png");
    assert_eq!(capture["coordinate_space"], "window_pixels");
    assert_eq!(capture["source"], json!({"width":2,"height":2}));
    assert_eq!(capture["viewport"]["width"], 2);
    assert_eq!(capture["viewport"]["device_scale_factor"], 1.0);
    assert_eq!(
        capture["source_to_desktop"],
        json!({"origin_x":-10.0,"origin_y":20.0,
        "scale_x":1.0,"scale_y":1.0,"coordinate_space":"desktop_physical_pixels"})
    );
    assert_eq!(capture["surface_epoch"], "fixture-epoch");
    assert_eq!(capture["redacted"], false);
    assert_eq!(capture["redaction"]["scope"], "unredacted");
    assert_eq!(capture["captured_at"], "2026-11-28T22:00:00.000Z");
    assert_eq!(capture["revision"], 1);
    assert!(!capture.to_string().contains("input_token"));
    // The pixels travel once, as an image block; they are not repeated in the text.
    let text = wire["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains(&png(&wire)[..32]) && !text.contains("png_base64"));
    assert_eq!(wire["result"]["content"].as_array().unwrap().len(), 2);

    // A crop of the retained frame is served without asking the helper again.
    let crop_wire = client.wire(
        "adl_capture",
        json!({"session_id":session,"frame_id":capture["frame_id"],
        "region":{"x":0,"y":0,"width":1,"height":1}}),
    );
    let crop = Client::text(&crop_wire);
    assert_eq!(crop["frame_id"], capture["frame_id"]);
    assert_eq!(crop["source"], capture["source"]);
    assert_eq!(crop["source_to_desktop"], capture["source_to_desktop"]);
    assert_eq!(crop["output"]["width"], 1);
    assert_eq!(crop["output"]["height"], 1);
    assert_eq!(fake.count("capture"), 1);
    // A smaller overview keeps the frame and stays within the requested size.
    let overview = client.call(
        "adl_capture",
        json!({"session_id":session,"frame_id":capture["frame_id"],"max_dimension":64}),
    );
    assert!(overview["output"]["width"].as_u64().unwrap() <= 64);
    assert_eq!(fake.count("capture"), 1);

    // Malformed requests fail before the helper is asked and keep the session.
    let invalid = [
        json!({"max_dimension":63}),
        json!({"max_dimension":2049}),
        json!({"max_pixels":4095}),
        json!({"max_pixels":4_194_305}),
        json!({"region":{"x":0,"y":0,"width":1,"height":1}}),
        json!({"frame_id":capture["frame_id"],"region":{"x":0,"y":0,"width":0,"height":1}}),
        json!({"frame_id":capture["frame_id"],"region":{"x":0,"y":0,"width":3,"height":1}}),
        json!({"unexpected":true}),
    ];
    for extra in invalid {
        let mut request = json!({"session_id":session});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        let reply = client.call("adl_capture", request);
        assert!(
            matches!(error_code(&reply), "E_INVALID_ARGUMENT"),
            "{extra}: {reply}"
        );
    }
    assert_eq!(fake.count("capture"), 1);

    // Frame handles belong to their session and die with it.
    let other = client.open_session();
    let foreign = client.call(
        "adl_capture",
        json!({"session_id":other,"frame_id":capture["frame_id"]}),
    );
    assert!(foreign["ok"] != true, "{foreign}");
    assert_eq!(
        client.call("adl_close", json!({"session_id":session}))["closed"],
        true
    );
    let closed = client.call(
        "adl_capture",
        json!({"session_id":session,"frame_id":capture["frame_id"]}),
    );
    assert_eq!(error_code(&closed), "E_TARGET_NOT_FOUND", "{closed}");
    // A fresh capture always gets a fresh frame identity, even at the same revision.
    let again = client.call("adl_capture", json!({"session_id":other}));
    let and_again = client.call("adl_capture", json!({"session_id":other}));
    assert_ne!(again["frame_id"], and_again["frame_id"]);
    assert_eq!(again["revision"], and_again["revision"]);
}

// Replaces desktop-visual.test.ts: "${platform}: a native unavailable-capture
// flag cannot advertise pixels" and visual-engine.test.ts: "desktop without
// capture explicitly reports unsupported action".
#[test]
fn a_target_without_the_capture_capability_never_advertises_or_captures_pixels() {
    let (_dir, fake, mut client) = launch(json!({"discover":{"visual_capture":false}}), enabled());
    let listed = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(listed["targets"][0]["visual_capture"], false, "{listed}");
    let target = listed["targets"][0]["target_id"].as_str().unwrap();
    let opened = client.open_desktop(target, "background_semantic");
    let capabilities = opened["capabilities"].as_array().unwrap();
    for name in ["capture", "crop", "record"] {
        assert!(!capabilities.contains(&json!(name)), "{opened}");
    }
    let session = opened["session_id"].as_str().unwrap();
    let blocked = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(error_code(&blocked), "E_PRIVACY_BLOCKED", "{blocked}");
    let record = client.call("adl_record", json!({"session_id":session}));
    assert_eq!(error_code(&record), "E_PRIVACY_BLOCKED", "{record}");
    assert_eq!(fake.count("capture"), 0);
    // Semantic observation is unaffected.
    assert_eq!(client.observe(session)["ok"], true);
}

// Replaces desktop-visual.test.ts: "${platform}: static pixel masks are applied
// before image returns"; visual-native-metadata.test.ts for the redaction
// metadata that accompanies native and configured redaction.
#[test]
fn static_masks_and_native_redaction_are_applied_before_pixels_are_returned() {
    let (_dir, _fake, mut plain) = launch(json!({}), enabled());
    let session = plain.open_session();
    let unmasked = plain.wire("adl_capture", json!({"session_id":session}));

    let masks = json!({"enabled":true,"maskRegions":[{"x":0,"y":0,"width":1,"height":1}]});
    let (_dir, _fake, mut masked) = launch(json!({}), masks);
    let session = masked.open_session();
    let wire = masked.wire("adl_capture", json!({"session_id":session}));
    let metadata = Client::text(&wire);
    assert_eq!(metadata["redacted"], true, "{metadata}");
    assert_eq!(metadata["redaction"]["scope"], "configured_regions");
    assert_eq!(
        metadata["redaction"]["methods"],
        json!(["configured_regions"])
    );
    assert_eq!(metadata["redaction"]["complete"], false);
    assert_ne!(
        png(&wire),
        png(&unmasked),
        "the mask must change the pixels that leave the adapter"
    );
    // A crop of the masked frame cannot recover the masked pixels.
    let crop = masked.wire(
        "adl_capture",
        json!({"session_id":session,"frame_id":metadata["frame_id"],
        "region":{"x":0,"y":0,"width":1,"height":1}}),
    );
    assert_eq!(Client::text(&crop)["redacted"], true);

    // A mask outside the captured window fails closed.
    let outside = json!({"enabled":true,"maskRegions":[{"x":2,"y":0,"width":1,"height":1}]});
    let (_dir, _fake, mut client) = launch(json!({}), outside);
    let session = client.open_session();
    let blocked = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(error_code(&blocked), "E_PRIVACY_BLOCKED", "{blocked}");

    // Controls the helper itself redacted are reported as native redaction.
    let (_dir, _fake, mut client) = launch(
        json!({"ops":{"capture":[{"merge":{"redacted":true}}]}}),
        enabled(),
    );
    let session = client.open_session();
    let native = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(native["redacted"], true, "{native}");
    assert_eq!(native["redaction"]["scope"], "detected_regions");
    assert_eq!(native["redaction"]["methods"], json!(["native_controls"]));
}

// Replaces desktop-visual.test.ts: "${platform}: capture transport accepts a PNG
// reply over the semantic 64 KiB limit".
#[test]
fn the_capture_transport_accepts_replies_over_the_semantic_line_limit_up_to_its_own_bound() {
    let (_dir, _fake, mut client) =
        launch(json!({"ops":{"capture":[{"pad_to":100_000}]}}), enabled());
    let session = client.open_session();
    let accepted = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(accepted["ok"], true, "{accepted}");

    let limit = 12 * 1024 * 1024;
    let (_dir, fake, mut client) =
        launch(json!({"ops":{"capture":[{"pad_to":limit + 1}]}}), enabled());
    let session = client.open_session();
    let refused = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(error_code(&refused), "E_BACKEND_UNAVAILABLE", "{refused}");
    assert_eq!(fake.launches().len(), 1);
}

// Replaces desktop-visual.test.ts: "${platform}: malformed ${scenario} capture
// is rejected".
#[test]
fn malformed_capture_replies_are_rejected_and_the_helper_is_not_trusted_again() {
    let scenarios: Vec<(&str, Value, &str)> = vec![
        (
            "input token on a background session",
            json!({"merge":{"input_token":"unexpected"}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "null input token",
            json!({"result":{
            "png_base64":"iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==",
            "captured_at":"2026-11-28T22:00:00.000Z","coordinate_space":"window_pixels",
            "viewport":{"width":2,"height":2,"scroll_x":0.0,"scroll_y":0.0,"device_scale_factor":1.0},
            "source_to_desktop":{"origin_x":-10.0,"origin_y":20.0,"scale_x":1.0,"scale_y":1.0,
                "coordinate_space":"desktop_physical_pixels"},
            "surface_epoch":"fixture-epoch","redacted":false,"input_token":null}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "extra top-level field",
            json!({"merge":{"app_path":"C:\\private\\app.exe"}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "extra viewport field",
            json!({"merge":{"viewport":{"extra":true}}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "viewport coordinate space",
            json!({"merge":{"coordinate_space":"viewport_css_pixels"}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "transform space",
            json!({"merge":{"source_to_desktop":{"coordinate_space":"desktop_points_top_left"}}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "non-positive scale",
            json!({"merge":{"source_to_desktop":{"scale_x":0.0}}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "scrolled viewport",
            json!({"merge":{"viewport":{"scroll_x":3.0}}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "bad timestamp",
            json!({"merge":{"captured_at":"yesterday"}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "empty epoch",
            json!({"merge":{"surface_epoch":""}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "invalid base64",
            json!({"merge":{"png_base64":"%%%%%%%%%%%%%%%%"}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "not a PNG",
            json!({"merge":{"png_base64":"AAAAAAAAAAAAAAAAAAAA"}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "dimensions that do not match the PNG",
            json!({"merge":{"viewport":{"width":3,"height":3}}}),
            "E_BACKEND_UNAVAILABLE",
        ),
        (
            "dimensions outside the allowed range",
            json!({"merge":{"viewport":{"width":4097,"height":1}}}),
            "E_BACKEND_UNAVAILABLE",
        ),
    ];
    for (name, step, code) in scenarios {
        let (_dir, fake, mut client) = launch(json!({"ops":{"capture":[step.clone()]}}), enabled());
        let session = client.open_session();
        let rejected = client.call("adl_capture", json!({"session_id":session}));
        assert_eq!(error_code(&rejected), code, "{name}: {rejected}");
        let later = client.call("adl_targets", json!({"surface":"desktop"}));
        assert_eq!(
            error_code(&later),
            "E_BACKEND_UNAVAILABLE",
            "{name}: {later}"
        );
        assert_eq!(fake.launches().len(), 1, "{name}");
    }

    // A capture over the pixel budget is refused without distrusting the helper.
    let (_dir, fake, mut client) = launch(
        json!({"ops":{"capture":[{"merge":{"viewport":{"width":4096,"height":4096}}}]}}),
        enabled(),
    );
    let session = client.open_session();
    let huge = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(error_code(&huge), "E_RESOURCE_LIMIT", "{huge}");
    assert_eq!(
        client.call("adl_targets", json!({"surface":"desktop"}))["ok"],
        true
    );
    assert_eq!(fake.launches().len(), 1);
}

// Replaces visual-engine.test.ts: "ordinary capture failure preserves the
// session for retry" and "provider-reported timeout ..." (the error code half).
#[test]
fn an_ordinary_capture_failure_keeps_the_session_for_a_retry() {
    for code in ["E_INTERNAL", "E_TIMEOUT"] {
        let (_dir, fake, mut client) = launch(
            json!({"ops":{"capture":[{"error":{"code":code}}]}}),
            enabled(),
        );
        let session = client.open_session();
        let failed = client.call("adl_capture", json!({"session_id":session}));
        assert_eq!(error_code(&failed), code, "{failed}");
        let retried = client.call("adl_capture", json!({"session_id":session}));
        assert_eq!(retried["ok"], true, "{code}: {retried}");
        assert_eq!(fake.count("capture"), 2);
        assert_eq!(fake.launches().len(), 1);
    }
}

// Replaces desktop-visual.test.ts: "${platform}: cancelling capture invalidates
// the shared helper and other sessions"; visual-engine.test.ts: "capture
// cancellation closes session and rejects late image retention", "capture
// timeout closes session even when adapter resolves later", "shutdown cancels
// in-flight capture and rejects subsequent observations".
#[test]
fn cancelling_a_capture_stops_the_shared_helper_and_retains_no_late_image() {
    let (_dir, fake, mut client) = launch(
        json!({"ops":{"capture":[{}, {"delay_ms":30000}]}}),
        enabled(),
    );
    let first = client.open_session();
    let second = client.open_session();
    let kept = client.call("adl_capture", json!({"session_id":first}));
    assert_eq!(kept["ok"], true);
    let call = client.send_call("adl_capture", json!({"session_id":second}));
    fake.wait_request("capture", 2);
    client.cancel(call);
    // The cancelled capture can no longer be told apart from a dead helper:
    // every session built on it is invalid and nothing is respawned.
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let other = client.observe(&first);
        if other["error"]["code"] == "E_TARGET_NOT_FOUND" {
            break;
        }
        assert!(
            Instant::now() < until,
            "the sibling session stayed valid: {other}"
        );
        thread::sleep(Duration::from_millis(25));
    }
    for session in [&first, &second] {
        let reply = client.call("adl_capture", json!({"session_id":session}));
        assert_eq!(error_code(&reply), "E_TARGET_NOT_FOUND", "{reply}");
    }
    let old = client.call(
        "adl_capture",
        json!({"session_id":first,"frame_id":kept["frame_id"]}),
    );
    assert_eq!(error_code(&old), "E_TARGET_NOT_FOUND", "{old}");
    assert_eq!(fake.launches().len(), 1);
}

// Replaces visual-engine.test.ts: "concurrent captures serialize adapter work";
// visual-lifecycle.test.ts: "record and concurrent capture serialize adapter
// access and preserve sampled handles".
#[test]
fn concurrent_captures_and_a_record_serialize_their_adapter_work() {
    let (_dir, fake, mut client) = launch(json!({"ops":{"capture":[{"delay_ms":600}]}}), enabled());
    let first = client.open_session();
    let second = client.open_session();
    let a = client.send_call("adl_capture", json!({"session_id":first}));
    fake.wait_request("capture", 1);
    let b = client.send_call(
        "adl_record",
        json!({"session_id":second,"frame_count":2,"interval_ms":50}),
    );
    thread::sleep(Duration::from_millis(200));
    // Only two image replies may be in flight; a third request is refused up front.
    let refused = client.call("adl_capture", json!({"session_id":first}));
    assert_eq!(error_code(&refused), "E_RESOURCE_LIMIT", "{refused}");
    assert_eq!(
        fake.count("capture"),
        1,
        "the refused call never reached the helper"
    );
    let capture = client.wait(a);
    assert_eq!(Client::text(&capture)["ok"], true, "{capture}");
    let record = client.wait(b);
    // A record is the metadata block followed by one PNG per sampled frame.
    assert_eq!(
        record["result"]["content"].as_array().unwrap().len(),
        3,
        "{record}"
    );
    let record = Client::text(&record);
    let events = fake.events();
    let arrivals: Vec<u64> = events
        .iter()
        .filter(|event| event["event"] == "arrived" && event["request"]["op"] == "capture")
        .map(|event| event["at_ms"].as_u64().unwrap())
        .collect();
    let replies: Vec<u64> = events
        .iter()
        .filter(|event| event["event"] == "reply" && event["op"] == "capture")
        .map(|event| event["at_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(arrivals.len(), 3, "{events:?}");
    for next in 1..arrivals.len() {
        assert!(
            arrivals[next] >= replies[next - 1],
            "capture {next} overlapped the previous one"
        );
    }
    // The sampled frames stay retrievable by their handles.
    for frame in record["frames"].as_array().unwrap() {
        let crop = client.call(
            "adl_capture",
            json!({"session_id":second,"frame_id":frame["frame_id"],
            "region":{"x":0,"y":0,"width":1,"height":1}}),
        );
        assert_eq!(crop["ok"], true, "{crop}");
    }
    let invalid = client.call("adl_record", json!({"session_id":second,"frame_count":17}));
    assert_eq!(error_code(&invalid), "E_INVALID_ARGUMENT", "{invalid}");
}
