//! Frames, points, scrolling and typed fills through the real MCP server (`adl_act`). Real Chromium;
//! set ADL_NATIVE_TEST_CHROMIUM. Ports of tests/browser-frame-review, browser-point-handoff,
//! browser-scroll-proof and browser-form-names of the retired Node server.

use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
}

impl Client {
    fn launch(config: &Path, directory: &Path) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .current_dir(directory)
            .args([OsStr::new("--config"), config.as_os_str()])
            .env("PATH", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for key in [
            "ADL_BROWSER_EXECUTABLE",
            "ADL_MCP_PERMISSIONS",
            "ADL_MCP_RUNTIME_SETTINGS",
            "ADL_OPERATION_CONTROL",
            "ADL_OPERATION_EPOCH",
            "ADL_APPROVAL_URL",
            "ADL_APPROVAL_TOKEN",
            "ADL_APPROVAL_EPOCH",
            "ADL_NATIVE_BROWSER_JAVASCRIPT",
            "ADL_BUNDLED_HELPER_PATH",
            "ADL_BUNDLED_HELPER_SHA256",
        ] {
            command.env_remove(key);
        }
        let mut child = command.spawn().expect("spawn the native server");
        let input = child.stdin.take();
        let stream = child.stdout.take().unwrap();
        let (sender, output) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let value = serde_json::from_str::<Value>(&line).expect("MCP stdout is JSON");
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        let mut client = Self { child, input, output, next: 0 };
        let init = client.rpc(
            "initialize",
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"frames-test","version":"1"},"capabilities":{}}),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        client
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        writeln!(
            self.input.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        let response = self.output.recv_timeout(Duration::from_secs(35)).expect("native MCP reply");
        assert_eq!(response["id"], id);
        response
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let wire = self.rpc("tools/call", json!({"name": name, "arguments":args}));
        serde_json::from_str(wire["result"]["content"][0]["text"].as_str().expect("tool content")).unwrap()
    }

    fn observe(&mut self, session: &Value) -> Value {
        self.call("adl_observe", json!({"session_id":session,"view":"semantic"}))
    }

    /// Observe until the control shows up (frames load after the page does).
    fn control(&mut self, session: &Value, name: &str) -> (Value, u64) {
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let live = self.observe(session);
            if let Some(found) = live["elements"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["name"] == name))
            {
                return (found.clone(), live["revision"].as_u64().unwrap());
            }
            assert!(Instant::now() < until, "no control {name}: {live}");
            thread::sleep(Duration::from_millis(80));
        }
    }

    fn text_until(&mut self, session: &Value, expected: &str) {
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let page = self.call("adl_observe", json!({"session_id":session}));
            if page.to_string().contains(expected) {
                return;
            }
            assert!(Instant::now() < until, "{expected:?} did not render: {page}");
            thread::sleep(Duration::from_millis(60));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Site {
    origin: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn start(pages: fn(&str) -> String) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        socket.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let worker = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = socket.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let first = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_owned();
                let path = first.split(' ').nth(1).unwrap_or("/").to_owned();
                let body = pages(&path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { origin, stop, worker: Some(worker) }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn config(directory: &Path, origin: &str, dom_actions: bool) -> PathBuf {
    let path = directory.join("native.json");
    let chromium = PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").expect("ADL_NATIVE_TEST_CHROMIUM"));
    let mut settings = json!({"allowLoopback":true,"browserOrigins":[origin],
        "browserExecutable":chromium,"browserJavaScript":true});
    if dom_actions {
        settings["allowBrowserDomActions"] = json!(true);
    }
    std::fs::write(&path, settings.to_string()).unwrap();
    path
}

fn open(client: &mut Client, url: &str) -> Value {
    let opened = client.call("adl_open", json!({"url":url}));
    assert_eq!(opened["ok"], true, "{opened}");
    opened["session_id"].clone()
}

fn pages(path: &str) -> String {
    let path = path.split('?').next().unwrap_or("/");
    match path {
        "/scroll" => "<!doctype html><title>Scroll</title><body style='margin:0'>\
<section aria-label='Event log' style='height:100px;overflow:auto'><p style='height:600px'>Entries</p>\
<button type=button>Inside log</button></section><section aria-label='Short note' style='height:60px'>\
<button type=button>Inside note</button></section><div style='height:4000px'></div></body>"
            .to_owned(),
        "/fit" => "<!doctype html><title>Fit</title><button type=button>Only button</button>".to_owned(),
        "/child" => "<!doctype html><title>Child</title><style>body{margin:0}</style>\
<input aria-label='Served field' oninput=\"parent.document.getElementById('receipt').textContent+=' served-input='+this.value\" \
onchange=\"parent.document.getElementById('receipt').textContent+=' served-change='+this.value\">"
            .to_owned(),
        "/frames" => "<!doctype html><title>Frames</title><p id=receipt>ready</p>\
<iframe title='Inline' style='width:300px;height:80px;border:0' srcdoc='<button type=button onclick=\"parent.document.getElementById(`receipt`).textContent+=` inline-clicked`\">Inline button</button>'></iframe>\
<iframe title='Served' src='/child' style='width:300px;height:60px;border:0'></iframe>\
<div style='position:relative;height:50px'><span>Done</span></div>"
            .to_owned(),
        "/point" => "<!doctype html><title>Point</title><style>body{margin:0}\
#target{position:absolute;left:10px;top:10px;width:100px;height:80px}\
#cover{position:fixed;left:0;top:200px;width:300px;height:100px}</style>\
<button id=target type=button onclick=\"document.getElementById('out').textContent='target clicked'\"><span>Add item</span></button>\
<p id=out style='position:absolute;top:120px'>Ready</p>\
<button id=below type=button style='position:absolute;left:10px;top:220px;width:100px;height:40px'>Below cover</button><div id=cover></div>\
"
            .to_owned(),
        "/typed" => "<!doctype html><title>Typed</title><label>Day <input type=date aria-label=Day></label>\
<label>Count <input type=number min=1 max=9 aria-label=Count value=3></label>\
<output id=log></output><script>for(const type of ['input','change'])document.addEventListener(type,e=>{\
log.textContent+=' '+type+':'+e.target.getAttribute('aria-label')+'='+e.target.value},true)</script>"
            .to_owned(),
        _ => "<!doctype html><title>Home</title><p>home</p>".to_owned(),
    }
}

fn error_code(reply: &Value) -> &str {
    reply["error"]["code"].as_str().unwrap_or_default()
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_scroll_is_allowed_read_only_and_scrolls_the_region_of_a_control() {
    let site = Site::start(pages);
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path(), &site.origin, false);
    let mut client = Client::launch(&config, directory.path());
    let capabilities = client.call("adl_capabilities", json!({}));
    let actions = capabilities["adapters"]["browser"]["actions"].to_string();
    assert!(actions.contains("scroll") && !actions.contains("click"), "{actions}");
    let tools = client.rpc("tools/list", json!({}));
    let act = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "adl_act")
        .unwrap();
    assert!(act["inputSchema"]["properties"]["action"]["enum"].to_string().contains("scroll"));
    assert!(act["inputSchema"]["properties"].get("point").is_none(), "no point click without DOM actions");

    let session = open(&mut client, &format!("{}/scroll", site.origin));
    let (log, revision) = client.control(&session, "Event log");
    // A control of a read-only session is not clickable, but its region scrolls.
    let denied = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"click","element_id":log["id"]}),
    );
    assert_eq!(error_code(&denied), "E_POLICY_DENIED", "{denied}");
    let up = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"scroll","direction":"up","element_id":log["id"]}),
    );
    assert_eq!(up["moved"], false, "{up}");
    assert_eq!(up["warnings"][0]["code"], "scroll_at_edge", "{up}");
    let (inside, revision) = client.control(&session, "Inside log");
    let down = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"scroll","direction":"down","element_id":inside["id"]}),
    );
    assert_eq!(down["moved"], true, "{down}");
    // The scroll moved the log, not the page: scrolling the page itself is the same call without an element.
    let page = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":down["revision"],"action":"scroll","direction":"down"}),
    );
    assert_eq!(page["moved"], true, "{page}");

    let (note, revision) = client.control(&session, "Inside note");
    // The note does not overflow; the page is scrollable, so its page scroller is used.
    let by_note = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"scroll","direction":"down","element_id":note["id"]}),
    );
    assert_eq!(by_note["ok"], true, "{by_note}");
    // An element the session never observed names nothing.
    let unknown = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":by_note["revision"],"action":"scroll","direction":"down","element_id":"sem-999"}),
    );
    assert_eq!(error_code(&unknown), "E_STALE_STATE", "{unknown}");

    let fit = open(&mut client, &format!("{}/fit", site.origin));
    let (only, revision) = client.control(&fit, "Only button");
    let fits = client.call(
        "adl_act",
        json!({"session_id":fit,"expected_revision":revision,"action":"scroll","direction":"down","element_id":only["id"]}),
    );
    assert_eq!(error_code(&fits), "E_UNSUPPORTED_ACTION", "{fits}");
    assert_eq!(fits["error"]["reason"], "not_scrollable", "{fits}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_frame_controls_are_operated_through_adl_act() {
    let site = Site::start(pages);
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path(), &site.origin, true);
    let mut client = Client::launch(&config, directory.path());
    let session = open(&mut client, &format!("{}/frames", site.origin));
    let (button, revision) = client.control(&session, "Inline button");
    assert!(button["actions"].to_string().contains("click"), "{button}");
    let clicked = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"click","element_id":button["id"]}),
    );
    assert_eq!(clicked["ok"], true, "{clicked}");
    client.text_until(&session, "inline-clicked");
    let (field, revision) = client.control(&session, "Served field");
    assert!(field["actions"].to_string().contains("fill"), "{field}");
    let filled = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"fill","element_id":field["id"],"value":"hello"}),
    );
    assert_eq!(filled["ok"], true, "{filled}");
    client.text_until(&session, "served-input=hello served-change=hello");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_click_with_a_point_resolves_to_an_observed_control_or_refuses() {
    let site = Site::start(pages);
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path(), &site.origin, true);
    let mut client = Client::launch(&config, directory.path());
    let tools = client.rpc("tools/list", json!({}));
    let act = tools["result"]["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == "adl_act").unwrap();
    assert!(act["inputSchema"]["properties"]["point"].is_object());
    let session = open(&mut client, &format!("{}/point", site.origin));
    let (_, revision) = client.control(&session, "Add item");
    // The nested text of a button names the button.
    let clicked = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"click","point":{"x":31,"y":29}}),
    );
    assert_eq!(clicked["ok"], true, "{clicked}");
    client.text_until(&session, "target clicked");

    // Blank space, a revision that moved, a point outside the page and a covered control name nothing.
    let (_, revision) = client.control(&session, "Add item");
    for point in [json!({"x":600,"y":400}), json!({"x":5000,"y":5000})] {
        let refused = client.call(
            "adl_act",
            json!({"session_id":session,"expected_revision":revision,"action":"click","point":point}),
        );
        assert!(matches!(error_code(&refused), "E_STALE_STATE" | "E_INVALID_ARGUMENT"), "{refused}");
    }
    let covered = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"click","point":{"x":20,"y":230}}),
    );
    assert_eq!(error_code(&covered), "E_STALE_STATE", "{covered}");
    let old = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision - 1,"action":"click","point":{"x":31,"y":29}}),
    );
    assert_eq!(error_code(&old), "E_STALE_STATE", "{old}");
    let both = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"click","element_id":"sem-1","point":{"x":31,"y":29}}),
    );
    assert_eq!(error_code(&both), "E_INVALID_ARGUMENT", "{both}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_typed_fills_report_a_value_the_browser_changed() {
    let site = Site::start(pages);
    let directory = tempfile::tempdir().unwrap();
    let config = config(directory.path(), &site.origin, true);
    let mut client = Client::launch(&config, directory.path());
    let session = open(&mut client, &format!("{}/typed", site.origin));
    let (day, revision) = client.control(&session, "Day");
    assert!(day["actions"].to_string().contains("fill"), "{day}");
    let bad = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"fill","element_id":day["id"],"value":"not-a-date"}),
    );
    assert_eq!(error_code(&bad), "E_INVALID_ARGUMENT", "{bad}");
    let (day, revision) = client.control(&session, "Day");
    let good = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"fill","element_id":day["id"],"value":"2026-03-04"}),
    );
    assert_eq!(good["ok"], true, "{good}");
    client.text_until(&session, "input:Day=2026-03-04 change:Day=2026-03-04");
    let (count, revision) = client.control(&session, "Count");
    let out_of_step = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":revision,"action":"fill","element_id":count["id"],"value":"seven"}),
    );
    assert_eq!(error_code(&out_of_step), "E_INVALID_ARGUMENT", "{out_of_step}");
}
