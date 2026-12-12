//! `adl-acceptance run`: the 30-scenario business matrix through the Rust MCP server, real
//! Chromium and (on macOS) an owned AppKit fixture. A scripted tool client acts; no model is
//! called and no billed-token claim is made. `--browser-only` skips the macOS fixtures.

use crate::{
    actor::{run_scenario, McpActor, Prepare, StageContext, StageError, StageRunner},
    mcp::McpClient,
    model::{BusinessApp, SharedApp},
    native_fixture::{
        activity, helper_executable, native_executable, observer_executable, stage_context, total_events, NativeFixture,
        Observer, DESKTOP_APPLICATION_ID,
    },
    scenarios::{self, Scenario},
    sha256_hex,
    web_fixture::WebFixture,
    write_json,
};
use serde_json::{json, Map, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const USAGE: &str = "usage: adl-acceptance run --server <agentdesklink> [--mode pilot|matrix|human|automatic] \
[--out DIR] [--iterations N] [--start-delay SECONDS] [--root REPO] [--browser-only] \
[--call-timeout-ms N] [--stage-timeout-ms N]";

#[derive(Debug, Clone, PartialEq)]
pub struct Options {
    pub mode: String,
    pub out: Option<PathBuf>,
    pub iterations: u32,
    pub start_delay: u64,
    pub server: PathBuf,
    pub root: PathBuf,
    pub browser_only: bool,
    pub call_timeout_ms: u64,
    pub stage_timeout_ms: u64,
}

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut mode = "matrix".to_owned();
    let (mut out, mut server, mut root) = (None, None, None);
    let (mut iterations, mut start_delay, mut browser_only) = (60u32, 10u64, false);
    let (mut call_timeout_ms, mut stage_timeout_ms) = (5000u64, 8000u64);
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
        match flag.as_str() {
            "--mode" => mode = value()?,
            "--out" => out = Some(PathBuf::from(value()?)),
            "--server" => server = Some(PathBuf::from(value()?)),
            "--root" => root = Some(PathBuf::from(value()?)),
            "--iterations" => iterations = value()?.parse().map_err(|_| "--iterations must be an integer")?,
            "--start-delay" => start_delay = value()?.parse().map_err(|_| "--start-delay must be an integer")?,
            "--browser-only" => browser_only = true,
            "--call-timeout-ms" => call_timeout_ms = value()?.parse().map_err(|_| "--call-timeout-ms must be an integer")?,
            "--stage-timeout-ms" => stage_timeout_ms = value()?.parse().map_err(|_| "--stage-timeout-ms must be an integer")?,
            _ => return Err(format!("unknown option {flag}\n{USAGE}")),
        }
    }
    if !["pilot", "matrix", "human", "automatic"].contains(&mode.as_str()) {
        return Err(format!("--mode must be pilot, matrix, human or automatic\n{USAGE}"));
    }
    if mode == "automatic" && !(1..=500).contains(&iterations) {
        return Err("--iterations must be between 1 and 500".into());
    }
    if browser_only && mode == "human" {
        return Err("--browser-only has no human phase: the observer needs the macOS fixture".into());
    }
    let server = server.ok_or_else(|| format!("--server is required\n{USAGE}"))?;
    let root = root.map_or_else(std::env::current_dir, Ok).map_err(|e| e.to_string())?;
    Ok(Options { mode, out, iterations, start_delay, server, root, browser_only, call_timeout_ms, stage_timeout_ms })
}

fn civil(days: i64) -> (i64, i64, i64) {
    // Howard Hinnant's days-to-civil conversion.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

pub fn iso8601(time: SystemTime) -> String {
    let d = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let (secs, millis) = (d.as_secs() as i64, d.subsec_millis());
    let (y, m, day) = civil(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z", t / 3600, t % 3600 / 60, t % 60)
}

fn jst(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64 + 9 * 3600;
    let (y, m, day) = civil(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!("{y}/{m}/{day} {}:{:02}:{:02}", t / 3600, t % 3600 / 60, t % 60)
}

fn scenario(id: &str) -> Result<&'static Scenario, String> {
    scenarios::find(id).ok_or_else(|| format!("scenario {id} is missing from scenarios.json"))
}

fn summarize_rows(rows: &[&Value]) -> Value {
    let passed = rows.iter().filter(|r| r["ok"] == true).count();
    let categories: Map<String, Value> = ["browser", "native", "cross"]
        .iter()
        .map(|category| {
            let own: Vec<&&Value> = rows.iter().filter(|r| r["category"] == *category).collect();
            let ok = own.iter().filter(|r| r["ok"] == true).count();
            ((*category).to_owned(), json!({"attempted": own.len(), "passed": ok}))
        })
        .collect();
    json!({
        "attempted": rows.len(),
        "passed": passed,
        "failed": rows.len() - passed,
        "success_rate": if rows.is_empty() { Value::Null } else { json!(passed as f64 / rows.len() as f64) },
        "failures": rows.iter().filter(|r| r["ok"] != true).map(|r| json!({"id": r["id"], "error": r["error"]})).collect::<Vec<_>>(),
        "categories": categories,
    })
}

fn print(value: &Value) {
    println!("{value}");
}

fn io(error: impl std::fmt::Display) -> String {
    error.to_string()
}

struct Harness {
    actor: McpActor<McpClient>,
    app: SharedApp,
    web_origin: String,
    native: Option<NativeFixture>,
    observer: Option<Observer>,
    records: Mutex<Vec<Value>>,
}

impl Harness {
    fn evaluate(&self, scenario: &Scenario) -> Result<Value, String> {
        self.app.lock().map_err(|_| "business app lock poisoned")?.reset(&scenario.id)?;
        let before = self.observer.as_ref().map(Observer::snapshot).transpose().map_err(|e| e.to_string())?;
        let prepare = |s: &Scenario, index: usize| -> Result<Option<StageContext>, StageError> {
            if s.stages[index].surface == "desktop" {
                self.native.as_ref().ok_or_else(|| StageError::internal("no native fixture in browser-only mode"))?.prepare(s, index)?;
            }
            Ok(Some(stage_context(&self.web_origin, s, index)))
        };
        let prepare: Prepare = &prepare;
        let mut result = run_scenario(scenario, &self.actor as &dyn StageRunner, Some(prepare), &StageContext::default());
        if let (Some(observer), Some(before)) = (&self.observer, before) {
            let after = observer.snapshot().map_err(|e| e.to_string())?;
            let human = activity(&before, &after);
            result["no_observed_human_input"] = json!(total_events(&human) == 0.0);
            result["human_activity"] = human;
        }
        self.records.lock().map_err(|_| "records lock poisoned")?.push(result.clone());
        Ok(result)
    }

    /// The native and browser trial run at the same time, like the concurrent original.
    fn pair(&self, native: &Scenario, browser: &Scenario) -> Result<(Option<Value>, Value), String> {
        if self.native.is_none() {
            return Ok((None, self.evaluate(browser)?));
        }
        thread::scope(|scope| {
            let handle = scope.spawn(|| self.evaluate(native));
            let b = self.evaluate(browser);
            let n = handle.join().map_err(|_| "native trial thread panicked".to_owned())?;
            Ok((Some(n?), b?))
        })
    }
}

fn hashes(files: &[PathBuf], root: &Path) -> Result<Value, String> {
    let mut out = Map::new();
    for file in files {
        let bytes = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let name = file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace('\\', "/");
        out.insert(name, json!(sha256_hex(&bytes)));
    }
    Ok(Value::Object(out))
}

fn append_line(file: &Mutex<File>, row: &Value) {
    if let Ok(mut file) = file.lock() {
        let _ = writeln!(file, "{row}");
    }
}

pub fn run(options: &Options) -> Result<(), String> {
    if !options.browser_only && !cfg!(target_os = "macos") {
        return Err("Native acceptance requires this macOS host (use --browser-only for the browser scenarios)".into());
    }
    let root = options.root.canonicalize().map_err(io)?;
    let out = options.out.clone().unwrap_or_else(|| {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        root.join(format!("artifacts/business-acceptance-{stamp}"))
    });
    fs::create_dir_all(&out).map_err(io)?;
    let out = out.canonicalize().map_err(io)?;
    let started = iso8601(SystemTime::now());
    let mut source_files = vec![
        options.server.clone(),
        root.join("benchmarks/acceptance/scenarios.json"),
        std::env::current_exe().map_err(io)?,
    ];
    if !options.browser_only {
        source_files.extend([
            root.join("native/macos-ax/tools/business-fixture/main.swift"),
            root.join("native/macos-ax/tools/concurrency-monitor.swift"),
            helper_executable(&root),
            native_executable(&root),
            observer_executable(&root),
        ]);
    }
    let initial_hashes = hashes(&source_files, &root)?;
    let result = measure(options, &root, &out, &started, &source_files, &initial_hashes);
    if let Err(message) = &result {
        let summary = json!({
            "mode": options.mode,
            "harness_error": {"code": "HARNESS_ERROR", "message": message},
            "started": started, "finished": iso8601(SystemTime::now()),
        });
        let _ = write_json(&out.join("summary.json"), &summary);
    }
    result
}

fn measure(
    options: &Options,
    root: &Path,
    out: &Path,
    started: &str,
    source_files: &[PathBuf],
    initial_hashes: &Value,
) -> Result<(), String> {
    let app = BusinessApp::shared();
    let mut web = WebFixture::start(app.clone()).map_err(io)?;
    let native = if options.browser_only {
        None
    } else {
        Some(NativeFixture::start(&native_executable(root), app.clone()).map_err(|e| e.to_string())?)
    };
    let observer = if options.browser_only {
        None
    } else {
        Some(Observer::start(&observer_executable(root)).map_err(|e| e.to_string())?)
    };
    let outcome = measure_with(options, root, out, started, source_files, initial_hashes, &web, &app, native, observer);
    web.close();
    outcome
}

#[allow(clippy::too_many_arguments)]
fn measure_with(
    options: &Options,
    root: &Path,
    out: &Path,
    started: &str,
    source_files: &[PathBuf],
    initial_hashes: &Value,
    web: &WebFixture,
    app: &SharedApp,
    native: Option<NativeFixture>,
    observer: Option<Observer>,
) -> Result<(), String> {
    let mut policy = json!({
        "allowAllOperations": true, "restrictTargets": true, "allowedOrigins": [web.origin],
        "allowLoopback": true, "maxSessions": 8, "actionTimeoutMs": 5000,
        "browserTargets": [{"id": "business", "label": "Local business acceptance", "url": web.origin, "classification": "PUBLIC"}],
    });
    if !options.browser_only {
        policy["macos"] = json!({
            "helperPath": helper_executable(root), "appId": DESKTOP_APPLICATION_ID,
            "appPath": native_executable(root), "classification": "PUBLIC",
            "allowAllOperations": true, "restrictTargets": true,
        });
    }
    let policy_path = out.join("policy.json");
    write_json(&policy_path, &policy).map_err(io)?;
    let client = McpClient::start(&options.server, &policy_path, root).map_err(|e| e.to_string())?;
    client.initialize().map_err(|e| e.to_string())?;
    let tools = client.list_tools().map_err(|e| e.to_string())?;
    write_json(&out.join("tool-definitions.json"), &tools).map_err(io)?;
    let transcript = Mutex::new(OpenOptions::new().create(true).append(true).open(out.join("mcp-transcript.jsonl")).map_err(io)?);
    let actor = McpActor::new(client, Duration::from_millis(options.call_timeout_ms), Duration::from_millis(options.stage_timeout_ms))
        .on_call(move |row| append_line(&transcript, row));
    let harness = Harness {
        actor,
        app: app.clone(),
        web_origin: web.origin.clone(),
        native,
        observer,
        records: Mutex::new(Vec::new()),
    };
    let finished = drive(options, root, out, started, source_files, initial_hashes, &harness, &tools);
    if let Some(native) = &harness.native {
        native.close();
    }
    if let Some(observer) = &harness.observer {
        observer.close();
    }
    harness.actor.client().close();
    finished
}

#[allow(clippy::too_many_arguments)]
fn drive(
    options: &Options,
    root: &Path,
    out: &Path,
    started: &str,
    source_files: &[PathBuf],
    initial_hashes: &Value,
    harness: &Harness,
    tools: &Value,
) -> Result<(), String> {
    let mode = options.mode.as_str();
    let actor = &harness.actor;
    if let Some(native) = &harness.native {
        let _ = native;
        let targets = actor
            .call("adl_targets", &json!({"surface": "desktop"}), &crate::actor::Signal::new())
            .map_err(|e| e.to_string())?;
        let found = targets["targets"].as_array().is_some_and(|list| {
            list.iter().any(|t| t["application_id"] == DESKTOP_APPLICATION_ID && t["capture_only"] != true)
        });
        if !found {
            return Err("native fixture must be discoverable".into());
        }
    }
    let helper_pids = actor.client().child_pids();
    write_json(&out.join("scenarios.json"), &scenarios::source_json()).map_err(io)?;
    print(&json!({
        "event": "ready", "mode": mode, "out": out,
        "native_pid": harness.native.as_ref().map(|n| n.pid),
        "input_events_available": harness.observer.as_ref().map(|o| o.ready["input_events_available"].clone()),
        "records_input_content": false,
    }));
    let begin = |label: &str| -> Result<(), String> {
        if let (Some(observer), Some(native)) = (&harness.observer, &harness.native) {
            observer.begin(label, native.pid, &helper_pids).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    let end = || -> Result<Option<Value>, String> {
        harness.observer.as_ref().map(|o| o.end().map_err(|e| e.to_string())).transpose()
    };
    begin("warmup")?;
    let mut warmups = Vec::new();
    for id in if harness.native.is_some() { vec!["B04", "N14"] } else { vec!["B04"] } {
        let result = harness.evaluate(scenario(id)?)?;
        print(&json!({"event": "warmup", "id": id, "ok": result["ok"], "error": result["error"]}));
        warmups.push(result);
    }
    write_json(&out.join("warmup.json"), &Value::Array(warmups)).map_err(io)?;
    harness.records.lock().map_err(|_| "records lock")?.clear();
    let (n14, b04) = (scenario("N14")?, scenario("B04")?);
    let mut trials: Vec<Value> = Vec::new();
    let mut summary: Value;
    let records_snapshot = || harness.records.lock().map(|r| r.clone()).unwrap_or_default();
    if mode == "pilot" || mode == "matrix" {
        begin("matrix")?;
        let pilot = ["B04", "N14", "N17", "X25", "X27"];
        let selected: Vec<&Scenario> = scenarios::scenarios()
            .iter()
            .filter(|s| mode == "matrix" || pilot.contains(&s.id.as_str()))
            .filter(|s| harness.native.is_some() || s.stages.iter().all(|stage| stage.surface == "browser"))
            .collect();
        for scenario in selected {
            let row = harness.evaluate(scenario)?;
            print(&json!({
                "event": "scenario", "id": row["id"], "name": row["name"], "ok": row["ok"],
                "error": row["error"], "duration_ms": row["duration_ms"], "human_activity": row["human_activity"],
            }));
            write_json(&out.join("results.json"), &Value::Array(records_snapshot())).map_err(io)?;
        }
        let monitor = end()?;
        if let Some(monitor) = &monitor {
            write_json(&out.join("human-monitor.json"), monitor).map_err(io)?;
        }
        let records = records_snapshot();
        let rows: Vec<&Value> = records.iter().collect();
        summary = json!({"mode": mode});
        merge(&mut summary, summarize_rows(&rows));
        summary["monitor"] = monitor.unwrap_or(Value::Null);
        write_json(&out.join("results.json"), &Value::Array(records.clone())).map_err(io)?;
    } else if mode == "automatic" {
        begin("automatic")?;
        for i in 0..options.iterations {
            let (native_row, browser_row) = harness.pair(n14, b04)?;
            let mut trial = json!({"trial": i + 1, "browser": browser_row});
            if let Some(n) = &native_row {
                trial["native"] = n.clone();
            }
            print(&json!({
                "event": "automatic_trial", "trial": i + 1,
                "native_ok": native_row.as_ref().map(|n| n["ok"].clone()),
                "native_error": native_row.as_ref().map(|n| n["error"].clone()),
                "browser_ok": trial["browser"]["ok"],
            }));
            trials.push(trial);
            write_json(&out.join("automatic-trials.json"), &Value::Array(trials.clone())).map_err(io)?;
        }
        let monitor = end()?;
        let natives: Vec<&Value> = trials.iter().filter_map(|t| t.get("native")).collect();
        let browsers: Vec<&Value> = trials.iter().map(|t| &t["browser"]).collect();
        summary = json!({
            "mode": mode, "native": summarize_rows(&natives), "browser": summarize_rows(&browsers),
            "monitor": monitor, "controlled_human_participation": false,
        });
    } else {
        let grace = options.start_delay * 1000;
        print(&json!({"event": "human_countdown", "starts_in_ms": grace}));
        thread::sleep(Duration::from_millis(grace));
        let mut phases_result = Vec::new();
        for (label, seconds) in [("control", 30u64), ("typing", 50), ("pointer", 50), ("switching", 50)] {
            begin(label)?;
            let phase_start = Instant::now();
            let mut phase_rows: Vec<Value> = Vec::new();
            print(&json!({
                "event": "human_phase", "label": label, "duration_seconds": seconds, "started_jst": jst(SystemTime::now()),
            }));
            while phase_start.elapsed() < Duration::from_secs(seconds) {
                let (native_row, browser_row) = harness.pair(n14, b04)?;
                let native_row = native_row.ok_or("human mode needs the native fixture")?;
                let row = json!({"label": label, "trial": trials.len() + 1, "native": native_row, "browser": browser_row});
                print(&json!({
                    "event": "human_trial", "label": label, "trial": row["trial"],
                    "native_ok": row["native"]["ok"], "native_error": row["native"]["error"],
                    "browser_ok": row["browser"]["ok"],
                }));
                trials.push(row.clone());
                phase_rows.push(row);
                write_json(&out.join("human-trials.json"), &Value::Array(trials.clone())).map_err(io)?;
                thread::sleep(Duration::from_millis(100));
            }
            let monitor = end()?.unwrap_or(Value::Null);
            let native_rows: Vec<&Value> = phase_rows.iter().map(|r| &r["native"]).collect();
            let browser_rows: Vec<&Value> = phase_rows.iter().map(|r| &r["browser"]).collect();
            let row = json!({
                "label": label,
                "duration_ms": phase_start.elapsed().as_millis() as u64,
                "monitor": monitor,
                "native": summarize_rows(&native_rows),
                "browser": summarize_rows(&browser_rows),
                "guard_stops": native_rows.iter().filter(|r| r["error"]["code"] == "E_FOCUS_CHANGED").count(),
                "human_activity_observed": total_events(&monitor) > 0.0,
            });
            let mut event = row.clone();
            event["event"] = json!("phase_complete");
            print(&event);
            phases_result.push(row);
            write_json(&out.join("phases.json"), &Value::Array(phases_result.clone())).map_err(io)?;
        }
        summary = json!({
            "mode": mode, "phases": phases_result, "scripted_trials": trials.len(), "records_input_content": false,
        });
    }
    let final_hashes = hashes(source_files, root)?;
    if &final_hashes != initial_hashes {
        return Err("Acceptance executable/source changed during measurement".into());
    }
    let calls = actor.records();
    let sum = |f: fn(&crate::actor::CallRecord) -> usize| calls.iter().map(f).sum::<usize>();
    let scope = if harness.native.is_some() {
        "Local dummy business reproduction via actual MCP, real Chromium and AppKit AX. Scripted tool client, no model inference or billed-token measurement. Human mode records participant activity; automatic mode makes no controlled human-participation claim. No input synthesis."
    } else {
        "Browser-only run: local dummy business reproduction via actual MCP and real Chromium. Scripted tool client, no model inference or billed-token measurement. No native fixture and no human-activity observer."
    };
    merge(
        &mut summary,
        json!({
            "started": started, "finished": iso8601(SystemTime::now()),
            "platform": std::env::consts::OS, "arch": std::env::consts::ARCH,
            "runner": format!("adl-acceptance {}", env!("CARGO_PKG_VERSION")),
            "scope": scope,
            "tool_call_count": calls.len(),
            "request_bytes": sum(|r| r.request_bytes),
            "response_bytes": sum(|r| r.response_bytes),
            "tool_definition_bytes": serde_json::to_vec(tools).map_or(0, |v| v.len()),
            "model_usage": Value::Null,
            "source_hashes": initial_hashes,
            "input_events_available": harness.observer.as_ref().map(|o| o.ready["input_events_available"].clone()),
        }),
    );
    write_json(&out.join("summary.json"), &summary).map_err(io)?;
    let mut complete = json!({"event": "complete", "out": out});
    merge(&mut complete, summary);
    print(&complete);
    Ok(())
}

fn merge(target: &mut Value, extra: Value) {
    if let (Some(target), Value::Object(extra)) = (target.as_object_mut(), extra) {
        for (key, value) in extra {
            target.insert(key, value);
        }
    }
}
