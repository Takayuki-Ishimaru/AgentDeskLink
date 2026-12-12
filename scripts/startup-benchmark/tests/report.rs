use adl_startup_benchmark::{Options, diagnostics, parse_args, summarize};
use serde_json::json;
use std::{ffi::OsString, path::PathBuf};

fn parse(args: &[&str]) -> Result<Options, &'static str> {
    parse_args(args.iter().copied().map(OsString::from))
}

#[test]
fn default_attempts_and_explicit_paths() {
    let defaults = parse(&[]).unwrap();
    assert_eq!(defaults.attempts, 3);
    assert_eq!(defaults.output, None);
    let result = parse(&[
        "--server",
        "a server",
        "--chromium",
        "a browser",
        "--attempts",
        "10",
        "--output",
        "a report.json",
    ])
    .unwrap();
    assert_eq!(result.attempts, 10);
    assert_eq!(result.server, Some(PathBuf::from("a server")));
    assert_eq!(result.chromium, Some(PathBuf::from("a browser")));
    assert_eq!(result.output, Some(PathBuf::from("a report.json")));
    assert_eq!(parse(&["--attempts", "1"]).unwrap().attempts, 1);
}

#[test]
fn rejects_malformed_or_duplicate_options() {
    for attempts in [
        "0",
        "11",
        "-1",
        "1.0",
        "1.5",
        "1e0",
        "abc",
        " ",
        "",
        "4294967296",
        "+3",
    ] {
        assert!(parse(&["--attempts", attempts]).is_err(), "{attempts}");
    }
    for args in [
        vec!["--unknown", "value"],
        vec!["--attempts"],
        vec!["--output"],
        vec!["--output", "--server"],
        vec!["--output", "  "],
        vec!["--attempts", "2", "--attempts", "1"],
        vec!["--server", "one", "--server", "two"],
        vec!["--chromium", ""],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
}

#[test]
#[cfg(unix)]
fn native_paths_keep_non_utf8_bytes() {
    use std::os::unix::ffi::OsStringExt;
    let path = OsString::from_vec(vec![b'p', 0xff]);
    let parsed = parse_args(["--output".into(), path.clone()]).unwrap();
    assert_eq!(parsed.output, Some(PathBuf::from(path)));
}

#[test]
fn aggregate_keeps_first_result_and_never_counts_retries() {
    let rows = [
        json!({"success":false}),
        json!({"success":true}),
        json!({"success":true}),
        json!({"success":false}),
    ];
    assert_eq!(
        summarize(&rows),
        json!({
            "total_attempts":4,"successes":2,"failures":2,"first_attempt_success":false,
            "first_attempt_success_rate":0.5,"retries":0,
        })
    );
    assert_eq!(
        summarize(&[]),
        json!({
            "total_attempts":0,"successes":0,"failures":0,"first_attempt_success":null,
            "first_attempt_success_rate":0.0,"retries":0,
        })
    );
    assert_eq!(
        summarize(&rows[..3]),
        json!({
            "total_attempts":3,"successes":2,"failures":1,"first_attempt_success":false,
            "first_attempt_success_rate":2.0 / 3.0,"retries":0,
        })
    );
}

#[test]
fn nested_diagnostics_keep_only_known_bounded_fields() {
    let capabilities = json!({"startup":{
        "sessions": {"attempts":4,"successful":3,"failed":1,"running":0,
                      "first_attempt_succeeded":false,"url":"http://secret.invalid/",
                      "last":{"outcome":"failed","failed_stage":"adapter_open","stages_ms":{
                          "initialization":20.6,"adapter_open":0.49,"request_history":23,"navigation":-1}}},
        "browser":{"attempts":1,"failed":9007199254740992_u64,"running":1.5,
                   "last":{"outcome":"unknown","failed_stage":"name","stages_ms":{"browser_launch":120001}}},
    }});
    let (source, payload) = diagnostics(Some(&capabilities), Some(&json!({"attempts":9})));
    assert_eq!(source, Some("capabilities"));
    assert_eq!(
        payload.unwrap(),
        json!({
            "sessions":{"attempts":4,"successful":3,"failed":1,"running":0,
                        "first_attempt_succeeded":false,"outcome":"failed","failed_stage":"adapter_open",
                        "stages_ms":{"initialization":21,"adapter_open":0}},
            "browser":{"attempts":1},
        })
    );
}

#[test]
fn invalid_capabilities_fall_back_to_browser_and_empty_reports_are_null() {
    let capabilities =
        json!({"startup":{"sessions":[{"attempts":10}], "browser":{"unknown":true}}});
    let browser =
        json!({"attempts":1,"last":{"outcome":"succeeded","stages_ms":{"browser_launch":22.4}}});
    assert_eq!(
        diagnostics(Some(&capabilities), Some(&browser)),
        (
            Some("browser.startupDiagnostics"),
            Some(json!({"attempts":1,"outcome":"succeeded","stages_ms":{"browser_launch":22}})),
        )
    );
    assert_eq!(diagnostics(Some(&capabilities), None), (None, None));
    let legacy = json!({"browser_startup_diagnostics":{"attempts":8}});
    assert_eq!(
        diagnostics(Some(&legacy), Some(&browser)),
        (Some("capabilities"), Some(json!({"attempts":8})))
    );
}
