mod containment;
mod fixture;
mod mcp;

use adl_startup_benchmark::{Options, diagnostics, parse_args, summarize};
use fixture::Fixture;
use mcp::{Client, Error};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const USAGE: &str = "Usage: adl-startup-benchmark --server NATIVE_MCP --chromium CHROME [--attempts 1..10] [--output REPORT.json]";

fn millis(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 100_000.0).round() / 100.0
}

fn attempt(
    server: &Path,
    config: &Path,
    cwd: &Path,
    number: u32,
    timeouts: (Duration, Duration),
) -> Value {
    let (timeout, cleanup) = timeouts;
    let started = Instant::now();
    let deadline = started + timeout;
    let mut report = json!({"attempt":number,"success":false,"cleanup_completed":true,"retries":0});
    let mut client = match Client::start(server, config, cwd) {
        Ok(client) => client,
        Err(error) => {
            report["error_code"] = json!(error.code());
            report["elapsed_ms"] = json!(millis(started.elapsed()));
            return report;
        }
    };
    let mut session = None;
    let result = (|| {
        client.initialize(deadline)?;
        report["initialize_elapsed_ms"] = json!(millis(started.elapsed()));
        let target = client.tool("adl_targets", json!({"surface":"browser"}), deadline)?;
        let targets = target["targets"].as_array().ok_or(Error::Protocol)?;
        let [target] = targets.as_slice() else {
            return Err(Error::Protocol);
        };
        let target = identifier(&target["target_id"], "t_")?;
        let opened_at = Instant::now();
        let opened = client.tool("adl_open", json!({"target_id":target}), deadline)?;
        session = Some(identifier(&opened["session_id"], "s_")?.to_owned());
        report["open_elapsed_ms"] = json!(millis(opened_at.elapsed()));
        let observing = Instant::now();
        let observed = client.tool(
            "adl_observe",
            json!({"session_id":session,"byte_budget":4096}),
            deadline,
        )?;
        if !observed["elements"].as_array().is_some_and(|elements| {
            elements.iter().any(|element| {
                element["value"]
                    .as_str()
                    .is_some_and(|value| value.contains(fixture::READY))
            })
        }) {
            return Err(Error::Protocol);
        }
        report["followup_observation_elapsed_ms"] = json!(millis(observing.elapsed()));
        report["total_open_and_observation_ms"] = json!(millis(opened_at.elapsed()));
        Ok::<_, Error>(())
    })();
    report["elapsed_ms"] = json!(millis(started.elapsed()));
    report["success"] = json!(result.is_ok());
    if let Err(error) = result {
        report["error_code"] = json!(error.code());
    }
    let cleanup_deadline = Instant::now() + cleanup;
    if let Some(session) = session {
        let closing = Instant::now();
        let closed = client
            .tool("adl_close", json!({"session_id":session}), cleanup_deadline)
            .is_ok();
        report["close_elapsed_ms"] = json!(millis(closing.elapsed()));
        report["session_closed"] = json!(closed);
    }
    if result.is_ok() && Instant::now() < deadline {
        let probe_deadline = deadline
            .min(cleanup_deadline)
            .min(Instant::now() + Duration::from_millis(300));
        let capabilities = client
            .tool("adl_capabilities", json!({}), probe_deadline)
            .ok();
        let (source, data) = diagnostics(capabilities.as_ref(), None);
        report["startup_diagnostics_source"] = json!(source);
        report["startup_diagnostics"] = json!(data);
    }
    report["cleanup_completed"] = json!(client.shutdown(cleanup_deadline));
    report
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{os::unix::fs::PermissionsExt, sync::Mutex};

    // Keep a concurrent fork from inheriting a writable server fixture.
    static SERVER_FIXTURES: Mutex<()> = Mutex::new(());

    fn fake_attempt(script: &str) -> Value {
        let _guard = SERVER_FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let server = directory.path().join("server");
        let config = directory.path().join("settings.json");
        fs::write(
            &server,
            format!("#!/bin/sh\n[ -z \"$PATH\" ] || exit 9\n{script}\n"),
        )
        .unwrap();
        fs::set_permissions(&server, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&config, "{}").unwrap();
        attempt(
            &server,
            &config,
            directory.path(),
            1,
            (Duration::from_millis(650), Duration::from_millis(160)),
        )
    }

    fn send(script: &mut String, payload: Value) {
        script.push_str("IFS= read -r request || exit 3\n");
        script.push_str(&format!("printf '%s\\n' '{}'\n", payload));
    }

    fn success(id: u64, value: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{
            "content":[{"type":"text","text":value.to_string()}]
        }})
    }

    fn flow(observation: Value) -> String {
        let mut script = String::new();
        send(
            &mut script,
            json!({"jsonrpc":"2.0","id":1,"result":{
                "protocolVersion":"2025-11-25","capabilities":{}
            }}),
        );
        script.push_str("IFS= read -r notification || exit 3\n");
        send(
            &mut script,
            success(2, json!({"ok":true,"targets":[{"target_id":"t_sample"}]})),
        );
        send(
            &mut script,
            success(3, json!({"ok":true,"session_id":"s_sample"})),
        );
        send(&mut script, success(4, observation));
        send(&mut script, success(5, json!({"ok":true})));
        script
    }

    #[test]
    fn only_correlated_success_with_the_fixture_marker_counts() {
        let mut script = flow(json!({"ok":true,"elements":[{"value":fixture::READY}]}));
        send(
            &mut script,
            success(
                6,
                json!({"ok":true,"startup":{
                    "browser":{"attempts":1,"url":"https://sensitive.example"}
                }}),
            ),
        );
        script.push_str("IFS= read -r unexpected && exit 4\nexit 0\n");
        let result = fake_attempt(&script);
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["session_closed"], true);
        assert_eq!(result["cleanup_completed"], true);
        assert_eq!(
            result["startup_diagnostics"]["browser"],
            json!({"attempts":1})
        );
        assert!(!result.to_string().contains("sensitive.example"));
        let wrong = fake_attempt(&flow(json!({"ok":true,"elements":[]})));
        assert_eq!(wrong["error_code"], "E_PROTOCOL", "{wrong}");
        let failed = fake_attempt(&flow(json!({"ok":false,"error":{"code":"E_PRIVATE"}})));
        assert_eq!(failed["error_code"], "E_TOOL_FAILED", "{failed}");
        assert_eq!(failed["session_closed"], true);
    }

    #[test]
    fn wrong_reply_identity_and_hung_child_are_reported_without_retry() {
        let wrong = fake_attempt(
            "IFS= read -r request; printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{}}'",
        );
        assert_eq!(wrong["error_code"], "E_PROTOCOL", "{wrong}");
        let timed = fake_attempt("IFS= read -r request; while :; do :; done");
        assert_eq!(timed["error_code"], "E_TIMEOUT", "{timed}");
        assert_eq!(timed["cleanup_completed"], false);
        assert_eq!(timed["retries"], 0);
    }

    #[test]
    fn benchmark_distinguishes_clean_nonzero_and_timed_out_shutdowns() {
        for (tail, clean) in [
            ("exit 0", true),
            ("exit 7", false),
            ("while :; do :; done", false),
        ] {
            let mut script = flow(json!({"ok":true,"elements":[{"value":fixture::READY}]}));
            send(&mut script, success(6, json!({"ok":true})));
            script.push_str("IFS= read -r unexpected && exit 4\n");
            script.push_str(tail);
            let result = fake_attempt(&script);
            assert_eq!(result["success"], true, "{tail}: {result}");
            assert_eq!(result["session_closed"], true, "{tail}: {result}");
            assert_eq!(result["cleanup_completed"], clean, "{tail}: {result}");
            assert_eq!(result["retries"], 0, "{tail}: {result}");
        }
    }
}

fn identifier<'a>(value: &'a Value, prefix: &str) -> Result<&'a str, Error> {
    value
        .as_str()
        .filter(|text| {
            text.len() <= 128
                && text
                    .strip_prefix(prefix)
                    .is_some_and(|tail| !tail.is_empty())
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
        .ok_or(Error::Protocol)
}

fn measure(options: &Options) -> io::Result<(Value, bool)> {
    containment::prepare()?;
    let server = options
        .server
        .as_deref()
        .ok_or(io::ErrorKind::InvalidInput)?
        .canonicalize()?;
    // Keep installed launcher paths rather than replacing symlinks the launcher might use.
    let chromium = std::path::absolute(
        options
            .chromium
            .as_deref()
            .ok_or(io::ErrorKind::InvalidInput)?,
    )?;
    if !server.is_file() || !chromium.is_file() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let fixture = Fixture::start()?;
    let directory = tempfile::tempdir()?;
    let config = directory.path().join("settings.json");
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "browserOrigins":[fixture.origin],"allowLoopback":true,"browserExecutable":chromium,
        }))?,
    )?;
    let mut attempts = Vec::new();
    for index in 1..=options.attempts {
        let mut observed = attempt(
            &server,
            &config,
            directory.path(),
            index,
            (ATTEMPT_TIMEOUT, CLEANUP_TIMEOUT),
        );
        let (descendants_clean, descendants_terminated) = containment::cleanup();
        let clean = descendants_clean && observed["cleanup_completed"] == true;
        observed["cleanup_completed"] = json!(clean);
        if descendants_terminated {
            observed["descendants_terminated"] = json!(true);
        }
        attempts.push(observed);
        if !clean {
            break;
        }
    }
    let summary = summarize(&attempts);
    let good = attempts.len() == options.attempts as usize
        && attempts.iter().all(|row| {
            row["success"] == true
                && row["cleanup_completed"] == true
                && row["session_closed"] == true
        });
    let mut report = json!({
        "schema_version":1,"runtime":"native","platform":std::env::consts::OS,
        "arch":std::env::consts::ARCH,"requested_attempts":options.attempts,
        "attempt_timeout_ms":ATTEMPT_TIMEOUT.as_millis(),
        "measured_at_unix":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        "attempts":attempts,
    });
    if let (Some(report), Some(summary)) = (report.as_object_mut(), summary.as_object()) {
        report.extend(summary.clone());
    }
    Ok((report, good))
}

fn write_report(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && (args[0] == OsStr::new("--help") || args[0] == OsStr::new("-h")) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Ok(options) = parse_args(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if options.server.is_none() || options.chromium.is_none() {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let (report, success) = match measure(&options) {
        Ok(report) => report,
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            eprintln!("Native startup measurement is available on Linux, macOS, and Windows.");
            return ExitCode::FAILURE;
        }
        Err(_) => {
            eprintln!(
                "Could not start the native benchmark. Check the supplied native executables and local fixture access."
            );
            return ExitCode::FAILURE;
        }
    };
    let mut bytes = serde_json::to_vec_pretty(&report).expect("serializable report");
    bytes.push(b'\n');
    let artifact = options
        .output
        .as_deref()
        .map(|path| write_report(path, &bytes))
        .transpose();
    if artifact.is_err() {
        eprintln!("Could not publish the startup metrics artifact.");
    }
    if io::stdout().lock().write_all(&bytes).is_err() || artifact.is_err() || !success {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
