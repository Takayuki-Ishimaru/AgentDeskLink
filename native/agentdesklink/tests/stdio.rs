#[path = "support/mod.rs"]
mod fake_desktop;

use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, channel},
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
    fn launch(args: &[&OsStr], directory: &Path) -> Self {
        Self::launch_wait(args, directory, None)
    }

    fn launch_wait(args: &[&OsStr], directory: &Path, gate: Option<Receiver<()>>) -> Self {
        Self::launch_wait_with_browser(args, directory, gate, None)
    }

    fn launch_wait_with_browser(
        args: &[&OsStr],
        directory: &Path,
        gate: Option<Receiver<()>>,
        browser: Option<&OsStr>,
    ) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .current_dir(directory)
            .args(args)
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
        if let Some(browser) = browser {
            command.env("ADL_BROWSER_EXECUTABLE", browser);
        }
        let mut child = command
            .spawn()
            .expect("spawn native binary with no Node on PATH");
        let input = child.stdin.take();
        let stream = child.stdout.take().unwrap();
        let (sender, output) = channel();
        thread::spawn(move || {
            if gate.is_some_and(|gate| gate.recv().is_err()) {
                return;
            }
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let value = serde_json::from_str::<Value>(&line).expect("MCP stdout is JSON");
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            output,
            next: 0,
        }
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
        let response = self
            .output
            .recv_timeout(Duration::from_secs(35))
            .expect("native MCP reply");
        assert_eq!(response["id"], id);
        response
    }

    fn initialize(&mut self) {
        let init = self.rpc("initialize", json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"native-test","version":"1"},"capabilities":{}}));
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let wire = self.rpc("tools/call", json!({"name": name, "arguments":args}));
        serde_json::from_str(
            wire["result"]["content"][0]["text"]
                .as_str()
                .expect("tool content"),
        )
        .unwrap()
    }

    fn await_exit(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

#[test]
fn native_stdio_backpressure_pauses_output_without_closing_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let (resume, paused) = channel();
    let mut client = Client::launch_wait(&[], dir.path(), Some(paused));
    let sender = client.input.as_mut().unwrap();
    for id in 1..=450 {
        writeln!(
            sender,
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"ping\"}}"
        )
        .unwrap();
    }
    thread::sleep(Duration::from_millis(120));
    resume.send(()).unwrap();
    for id in 1..=450 {
        let reply = client
            .output
            .recv_timeout(Duration::from_secs(3))
            .expect("paced MCP output");
        assert_eq!(reply["id"], id);
    }
    client.next = 450;
    assert_eq!(
        client.call("adl_capabilities", json!({}))["runtime"],
        "native"
    );
}

impl Drop for Client {
    fn drop(&mut self) {
        self.input.take();
        if !self.await_exit() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn native_stdio_negotiates_both_eras_and_has_no_ungranted_targets() {
    let dir = tempfile::tempdir().unwrap();
    let mut legacy = Client::launch(&[], dir.path());
    legacy.initialize();
    assert_eq!(
        legacy.call("adl_capabilities", json!({}))["runtime"],
        "native"
    );
    assert_eq!(legacy.call("adl_targets", json!({}))["targets"], json!([]));
    for url in [
        "http://127.0.0.1:1/",
        "https://www.example.com/",
        "http://localhost:8080/",
    ] {
        assert_eq!(
            legacy.call("adl_open", json!({"url":url}))["error"]["code"],
            "E_POLICY_DENIED"
        );
    }
    let mut modern = Client::launch(&[], dir.path());
    let meta = json!({"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}});
    let discovery = modern.rpc("server/discover", json!({"_meta":meta}));
    assert_eq!(
        discovery["result"]["supportedVersions"],
        json!(["2026-07-28"])
    );
    let tools = modern.rpc("tools/list", json!({"_meta":meta}));
    let tools = tools["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    let wait = tools
        .iter()
        .find(|tool| tool["name"] == "adl_wait")
        .unwrap();
    assert_eq!(wait["annotations"]["readOnlyHint"], true);
    assert!(tools.iter().any(|tool| tool["name"] == "adl_execute"));
    assert!(tools.iter().any(|tool| tool["name"] == "adl_task"));
}

fn await_task(client: &mut Client, task: &Value, states: &[&str]) -> Value {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let status = client.call("adl_task", json!({"task_id":task}));
        assert_eq!(status["ok"], true, "{status}");
        if status["status"]
            .as_str()
            .is_some_and(|state| states.contains(&state))
        {
            return status;
        }
        assert!(Instant::now() < until, "expected {states:?}, got {status}");
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn managed_generation_changes_revoke_the_running_native_process() {
    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    let epoch = "12345678-1234-1234-abcd-123456789abc";
    create_operation_control(&control, epoch);
    let mut launch = json!({"schemaVersion":2,"enabled":true,"owner":"fixture","generation":"g1","cwd":dir.path(),
        "env":{"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":epoch,
            "ADL_MCP_PERMISSIONS":"{\"allowLoopback\":true,\"browserOrigins\":[\"http://127.0.0.1:8001\"]}"}});
    create_managed_descriptor(&descriptor, &launch);
    let mut client = Client::launch(
        &[OsStr::new("--managed"), descriptor.as_os_str()],
        dir.path(),
    );
    client.initialize();
    assert_eq!(
        client.call("adl_targets", json!({}))["targets"][0]["origin"],
        "http://127.0.0.1:8001"
    );
    launch["generation"] = json!("g2");
    std::fs::write(&descriptor, launch.to_string()).unwrap();
    assert!(
        client.await_exit(),
        "managed server must exit while stdin is still open"
    );
}

fn create_managed_descriptor(path: &Path, launch: &Value) {
    adl_extension_core::write_config_descriptor(
        path,
        None,
        launch.to_string().as_bytes(),
        0o600,
        std::process::id(),
    )
    .unwrap();
}

fn create_operation_control(path: &Path, epoch: &str) {
    adl_extension_core::write_operation_control(
        path,
        None,
        json!({"epoch":epoch, "stopped":false})
            .to_string()
            .as_bytes(),
        0o600,
        std::process::id(),
    )
    .unwrap();
}

#[test]
fn native_stop_and_resume_never_reauthorize_a_running_server() {
    let dir = tempfile::tempdir().unwrap();
    let directory = dir.path().canonicalize().unwrap();
    let control = directory.join("operations.json");
    let descriptor = directory.join("launch.json");
    // What the sidecar's operation control writes (`operation_host`): a new
    // epoch with every change.
    let change = |operation: &str| set_operation_state(&control, operation == "stop");
    let initial = change("initialize");
    let launch = json!({
        "schemaVersion": 2, "enabled": true, "owner": "operation-fixture",
        "generation": "initial", "cwd": directory,
        "env": {"ADL_OPERATION_CONTROL": control, "ADL_OPERATION_EPOCH": initial["epoch"]},
    });
    create_managed_descriptor(&descriptor, &launch);
    let mut client = Client::launch(
        &[OsStr::new("--managed"), descriptor.as_os_str()],
        &directory,
    );
    client.initialize();

    let stopped = change("stop");
    let resumed = change("resume");
    assert_eq!(stopped["stopped"], true);
    assert_eq!(resumed["stopped"], false);
    assert_ne!(stopped["epoch"], initial["epoch"]);
    assert_ne!(resumed["epoch"], initial["epoch"]);
    assert_ne!(resumed["epoch"], stopped["epoch"]);
    assert!(client.await_exit());
    assert_eq!(
        std::fs::read(&descriptor).unwrap(),
        launch.to_string().as_bytes()
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn node_free_browser_opens_observes_and_navigates_granted_http_chromium() {
    use std::{
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };
    let executable = std::path::PathBuf::from(
        std::env::var_os("ADL_NATIVE_TEST_CHROMIUM")
            .expect("set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"),
    );
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let visited = Arc::new(Mutex::new(Vec::new()));
    let visits = Arc::clone(&visited);
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&stopping);
    let serving = thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut first = String::new();
            if reader.read_line(&mut first).is_err() {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok() && line != "\r\n" && !line.is_empty() {
                line.clear();
            }
            let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
            visits
                .lock()
                .unwrap()
                .push((first.starts_with("GET "), path.clone()));
            let (status, headers, body) = match path.as_str() {
                "/next" => (
                    "200 OK",
                    "",
                    "<title>Second page</title><h1>Node-free navigation verified</h1>",
                ),
                "/redirect" => ("302 Found", "Location: /trap\r\n", ""),
                _ => (
                    "200 OK",
                    "",
                    concat!(
                        "<title>Native page</title><h1>Native Chromium fixture</h1><p>fixture@example.org</p>",
                        "<a href='/next'>Next page</a><button>Sample button</button>",
                        "<a href='https://example.org/blocked'>External link</a>",
                        "<div data-adl-sensitive><a href='/trap'>PROTECTED_CANARY</a></div>",
                        "<input aria-label='Sample input' value=FORM_CANARY>",
                        "<a href='/trap'>First fixture link with a deliberately descriptive label that uses more of the semantic response budget.</a>",
                        "<a href='/trap'>Second fixture link with a deliberately descriptive label that uses more of the semantic response budget.</a>",
                        "<a href='/trap'>Third fixture link with a deliberately descriptive label that uses more of the semantic response budget.</a>",
                        "<a href='/trap'>Fourth fixture link with a deliberately descriptive label that uses more of the semantic response budget.</a>",
                        "<a href='/trap'>Fifth fixture link with a deliberately descriptive label that uses more of the semantic response budget.</a>",
                        "<a href='/trap'>Budget last</a>",
                        "<script>fetch('/write',{method:'POST'});document.body.innerText='SCRIPTS_RAN'</script><img src=/asset>",
                    ),
                ),
            };
            write!(stream, "HTTP/1.1 {status}\r\n{headers}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let config = dir.path().join("native.json");
    std::fs::write(
        &config,
        json!({"allowLoopback":true,"browserOrigins":[origin],"browserExecutable":executable})
            .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":format!("{origin}/")}));
    assert_eq!(
        opened["ok"],
        true,
        "native open: {opened}, HTTP requests: {:?}",
        *visited.lock().unwrap()
    );
    let id = opened["session_id"].as_str().unwrap();
    let observed = client.call("adl_observe", json!({"session_id":id,"byte_budget":1024}));
    let text = observed["elements"][0]["value"].as_str().unwrap();
    assert!(
        text.contains("Native Chromium fixture"),
        "actual Chromium observation: {observed}"
    );
    for secret in [
        "fixture@example.org",
        "PROTECTED_CANARY",
        "FORM_CANARY",
        "SCRIPTS_RAN",
    ] {
        assert!(
            !text.contains(secret),
            "unexpected protected text: {secret}"
        );
    }
    let full = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    let omitted = full["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["name"] == "Budget last")
        .unwrap();
    assert_eq!(omitted["actions"], json!(["follow_link"]));
    let semantic = client.call(
        "adl_observe",
        json!({"session_id":id,"view":"semantic","byte_budget":1024}),
    );
    assert_eq!(
        semantic["revision"], 1,
        "native semantic observation: {semantic}"
    );
    assert_eq!(semantic["truncated"], true);
    let encoded = semantic.to_string();
    assert!(encoded.len() <= 1024);
    assert!(!encoded.contains("Budget last"));
    for secret in [
        "PROTECTED_CANARY",
        "FORM_CANARY",
        "https://example.org",
    ] {
        assert!(!encoded.contains(secret), "semantic data leaked: {secret}");
    }
    let elements = semantic["elements"].as_array().unwrap();
    let next = elements
        .iter()
        .find(|element| element["name"] == "Next page")
        .unwrap();
    assert_eq!(next["role"], "link");
    // A link row shows where it leads (path only for the same origin), never a query secret.
    assert_eq!(next["href"], "/next");
    assert_eq!(next["actions"], json!(["follow_link"]));
    let button = elements
        .iter()
        .find(|element| element["name"] == "Sample button")
        .unwrap();
    assert_eq!(button["actions"], json!([]));
    let follow = |element_id: &Value, expected_revision| json!({"session_id":id,"expected_revision":expected_revision,"action":"follow_link","element_id":element_id});
    assert_eq!(
        client.call("adl_act", follow(&json!("missing-reference"), 1))["error"]["code"],
        "E_STALE_STATE"
    );
    assert_eq!(
        client.call("adl_act", follow(&omitted["id"], 1))["error"]["code"],
        "E_STALE_STATE"
    );
    assert_eq!(
        client.call("adl_act", follow(&button["id"], 1))["error"]["code"],
        "E_UNSUPPORTED_ACTION"
    );
    let moved = client.call("adl_act", follow(&next["id"], 1));
    assert_eq!(
        moved["revision"],
        2,
        "native navigation: {moved}, HTTP requests: {:?}",
        *visited.lock().unwrap()
    );
    assert_eq!(
        client.call(
            "adl_act",
            json!({"session_id":id,"expected_revision":1,"action":"read_state"})
        )["error"]["code"],
        "E_STALE_STATE"
    );
    for revision in [1, 2] {
        assert_eq!(
            client.call("adl_act", follow(&next["id"], revision))["error"]["code"],
            "E_STALE_STATE"
        );
    }
    assert!(
        client.call("adl_observe", json!({"session_id":id}))["elements"][0]["value"]
            .as_str()
            .unwrap()
            .contains("Node-free navigation verified")
    );
    assert_eq!(
        client.call("adl_act", json!({"session_id":id,"expected_revision":2,"action":"navigate","url":format!("{origin}/")}))["revision"],
        3
    );
    assert_eq!(
        client.call("adl_close", json!({"session_id":id}))["closed"],
        true
    );
    assert_eq!(
        client.call("adl_open", json!({"url":format!("{origin}/redirect")}))["ok"],
        false
    );
    stopping.store(true, Ordering::Release);
    serving.join().unwrap();
    assert_eq!(
        *visited.lock().unwrap(),
        vec![
            (true, "/".to_owned()),
            (true, "/next".to_owned()),
            (true, "/".to_owned()),
            (true, "/redirect".to_owned())
        ]
    );
}

struct HttpFixture {
    origin: String,
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl HttpFixture {
    fn start(
        mut serve: impl FnMut(&str, &[u8]) -> (&'static str, Vec<u8>) + Send + 'static,
    ) -> Self {
        Self::with_response_headers(move |headers, body| {
            let (content_type, body) = serve(headers, body);
            (content_type, "", body)
        })
    }

    fn with_response_headers(
        mut serve: impl FnMut(&str, &[u8]) -> (&'static str, &'static str, Vec<u8>) + Send + 'static,
    ) -> Self {
        use std::{
            io::Read,
            net::TcpListener,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        socket.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = socket.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut headers = String::new();
                let mut reader = BufReader::new(&stream);
                loop {
                    let before = headers.len();
                    if reader.read_line(&mut headers).unwrap_or_default() == 0
                        || &headers[before..] == "\r\n"
                    {
                        break;
                    }
                }
                if !headers.ends_with("\r\n\r\n") {
                    continue;
                }
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let (content_type, response_headers, body) = serve(&headers, &body);
                if write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{response_headers}\r\n", body.len()).is_ok() {
                    let _ = stream.write_all(&body);
                }
            }
        });
        Self {
            origin,
            stopped,
            worker: Some(worker),
        }
    }
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_configured_proxy_is_used_without_javascript() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    let direct_count = Arc::new(AtomicUsize::new(0));
    let seen_direct = Arc::clone(&direct_count);
    let origin = HttpFixture::start(move |_, _| {
        seen_direct.fetch_add(1, Ordering::AcqRel);
        ("text/html", b"Direct path must not load".to_vec())
    });
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen_proxy = Arc::clone(&requests);
    let proxy = HttpFixture::start(move |headers, _| {
        seen_proxy.lock().unwrap().push(headers.to_owned());
        (
            "text/html",
            b"<!doctype html><link rel=icon href='data:,'><main>Rust proxy fixture</main>".to_vec(),
        )
    });
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("proxy.json");
    let executable =
        std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &file,
        json!({
            "browserOrigins":[origin.origin], "allowLoopback":true,
            "browserProxyServer":proxy.origin, "browserProxyConnectByHostname":true,
            "browserExecutable":executable,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), file.as_os_str()],
        directory.path(),
    );
    client.initialize();
    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(
        capabilities["adapters"]["browser"]["configured_proxy"],
        true
    );
    assert_eq!(capabilities["adapters"]["browser"]["javascript"], false);
    let url = format!("{}/submit", origin.origin);
    let opened = client.call("adl_open", json!({"url":url}));
    assert_eq!(opened["ok"], true, "{opened}");
    let read = client.call("adl_observe", json!({"session_id":opened["session_id"]}));
    assert!(read.to_string().contains("Rust proxy fixture"), "{read}");
    let expected_host = origin.origin.strip_prefix("http://").unwrap();
    assert!(requests.lock().unwrap().iter().any(|request| {
        request.starts_with(&format!("GET {url} HTTP/1.1\r\n"))
            && request.contains(&format!("\r\nHost: {expected_host}\r\n"))
    }));
    assert_eq!(direct_count.load(Ordering::Acquire), 0);
    assert_eq!(
        client.call("adl_close", json!({"session_id":opened["session_id"]}))["closed"],
        true
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_javascript_and_exactly_one_approved_post() {
    use std::sync::{Arc, Mutex};
    let executable =
        std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let site = HttpFixture::start(move |headers, body| {
        let request = headers.lines().next().unwrap();
        if request.starts_with("POST ") {
            recorded
                .lock()
                .unwrap()
                .push((request.to_owned(), body.to_vec()));
            return ("text/html", b"<main>Sent</main>".to_vec());
        }
        ("text/html", br#"<script>
            document.addEventListener("DOMContentLoaded", () => {
                document.querySelector("main").textContent = "Rendered by native Chromium";
                fetch('/denied', {method: 'POST', body: 'unapproved'}).catch(() => {});
            });
            </script><main></main><form id="fixture" action="/submit?mode=fixture" method="post">
            <input type="text" name="note" value="original"><button type="submit">Send</button></form>"#.to_vec())
    });
    let token = "T".repeat(43);
    let expected_auth = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let epoch = "11111111-1111-4111-8111-111111111111";
    let decision = Arc::new(Mutex::new("pending"));
    let broker_decision = Arc::clone(&decision);
    let mut entry = Value::Null;
    let broker = HttpFixture::start(move |headers, body| {
        let mut state = broker_decision.lock().unwrap();
        assert!(headers.to_ascii_lowercase().contains(&expected_auth));
        let request = headers.lines().next().unwrap();
        if request.starts_with("POST /v1/requests ") {
            let submitted: Value = serde_json::from_slice(body).unwrap();
            assert_eq!(submitted["control_epoch"], epoch);
            assert_eq!(submitted["summary"]["surface"], "browser");
            assert_eq!(submitted["summary"]["target"], "POST /submit");
            let details = &submitted["summary"]["details"];
            assert_eq!(details[0], "Query \"mode\" = \"fixture\"");
            assert_eq!(
                details[1],
                if entry.is_null() {
                    "Field \"note\" = \"1\""
                } else {
                    "Field \"note\" = \"[redacted]\""
                }
            );
            assert!(!String::from_utf8_lossy(body).contains("fixture@example.org"));
            entry = submitted;
        }
        let consume = request.starts_with("DELETE ") && *state == "approved";
        if consume {
            *state = "consumed";
        }
        (
            "application/json",
            json!({"v":1,"request_id":entry["request_id"],
            "binding":entry["binding"],"expires_at":entry["expires_at"],"status":*state,
            "consumed_now":consume})
            .to_string()
            .into_bytes(),
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, epoch);
    let launch = json!({"schemaVersion":2,"enabled":true,"owner":"fixture","generation":"g1","cwd":dir.path(),
        "env":{"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":epoch,
            "ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":epoch,
            "ADL_BROWSER_EXECUTABLE":executable,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
            "ADL_MCP_PERMISSIONS":json!({"allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask"}).to_string()}});
    create_managed_descriptor(&descriptor, &launch);
    let mut client = Client::launch(
        &[OsStr::new("--managed"), descriptor.as_os_str()],
        dir.path(),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "native open: {opened}");
    let id = opened["session_id"].as_str().unwrap();
    let observed = client.call("adl_observe", json!({"session_id":id}));
    assert!(
        observed.to_string().contains("Rendered by native Chromium"),
        "{observed}"
    );
    let forms = client.call("adl_forms", json!({"session_id":id}));
    assert_eq!(forms["forms"][0]["field_names"], json!(["note"]), "{forms}");
    let mut prepare = json!({"session_id":id,"expected_revision":1,"selector":forms["forms"][0]["selector"],
        "fields":[{"name":"note","value":"1"}]});
    let prepared = client.call("adl_prepare_form", prepare.clone());
    assert_eq!(prepared["status"], "pending", "{prepared}");
    assert_eq!(prepared["request_id"], prepared["confirmation_id"]);
    assert!(!prepared.to_string().contains("fixture@example.org"));
    let listed = client.call("adl_approvals", json!({}));
    assert_eq!(listed["requests"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["requests"][0]["request_id"], prepared["request_id"]);
    let expiry = |client: &mut Client| {
        client.call("adl_sessions", json!({}))["sessions"][0]["expires_at"].as_u64().unwrap()
    };
    let before = expiry(&mut client);
    thread::sleep(Duration::from_millis(250));
    let lookup = client.call("adl_approvals", json!({"request_id":prepared["request_id"],
        "session_id":id,"wait_ms":20}));
    assert_eq!(lookup["requests"][0]["status"], "pending", "{lookup}");
    assert_eq!(lookup["timed_out"], true);
    assert!(before.abs_diff(expiry(&mut client)) < 100, "request lookup renewed the session lease");
    let other = client.call("adl_approvals", json!({"request_id":prepared["request_id"],
        "session_id":"s_other"}));
    assert_eq!(other["requests"], json!([]));
    let waiting = client.call("adl_approvals", json!({"session_id":id,"wait_ms":30}));
    assert_eq!(waiting["status"], "pending", "{waiting}");
    assert_eq!(waiting["timed_out"], true);
    assert_eq!(waiting["confirmation_id"], prepared["confirmation_id"]);
    assert_eq!(
        client.call("adl_approvals", json!({"session_id":id,"wait_ms":30001}))["error"]["code"],
        "E_INVALID_ARGUMENT"
    );
    let mut commit = json!({"session_id":id,"expected_revision":1,"action":"commit","confirmation_id":prepared["confirmation_id"]});
    let start_commit_task = |client: &mut Client, action: &Value| {
        let submitted = client.call(
            "adl_execute",
            json!({
                "steps":[action,{"session_id":id,"action":"read_state"}],
                "expected_revisions":{(id):action["expected_revision"]},
            }),
        );
        assert_eq!(submitted["ok"], true, "{submitted}");
        let task = await_task(
            client,
            &submitted["task_id"],
            &["blocked_on_approval", "failed"],
        );
        assert_eq!(task["status"], "blocked_on_approval", "{task}");
        assert_eq!(task["pending_request_id"], action["confirmation_id"]);
        assert_eq!(task["next_step_index"], 0);
        assert_eq!(task["results"][1]["status"], "not_executed");
        task["task_id"].clone()
    };
    let pending = client.call("adl_act", commit.clone());
    assert_eq!(pending["status"], "pending", "{pending}");
    assert!(requests.lock().unwrap().is_empty());
    let denied_task = start_commit_task(&mut client, &commit);
    *decision.lock().unwrap() = "denied";
    assert_eq!(
        client.call("adl_act", commit.clone())["error"]["code"],
        "E_APPROVAL_DENIED"
    );
    let denied = await_task(&mut client, &denied_task, &["failed"]);
    assert_eq!(denied["results"][0]["error"]["code"], "E_APPROVAL_DENIED");
    let receipt = client.call("adl_approvals", json!({"request_id":commit["confirmation_id"]}));
    assert_eq!(receipt["requests"][0]["status"], "denied", "{receipt}");
    assert!(receipt["requests"][0].get("sent").is_none());
    assert_eq!(client.call("adl_approvals", json!({}))["requests"], json!([]));
    assert!(requests.lock().unwrap().is_empty());
    *decision.lock().unwrap() = "pending";
    prepare["fields"][0]["value"] = json!("fixture@example.org");
    let reported = client.call("adl_prepare_form", prepare.clone());
    let query = json!({"request_id":reported["request_id"],"session_id":id});
    *decision.lock().unwrap() = "denied";
    assert_eq!(client.call("adl_approvals", query.clone())["requests"][0]["status"], "denied");
    *decision.lock().unwrap() = "approved";
    assert_eq!(client.call("adl_approvals", query)["requests"][0]["status"], "denied");
    let polled_commit = json!({"session_id":id,"expected_revision":1,"action":"commit",
        "confirmation_id":reported["confirmation_id"]});
    assert_eq!(client.call("adl_act", polled_commit)["error"]["code"], "E_STALE_STATE");
    assert!(requests.lock().unwrap().is_empty());
    *decision.lock().unwrap() = "pending";
    // A human's denial is final for that exact form: asked again, it is refused with the denied request's id.
    let again = client.call("adl_prepare_form", prepare.clone());
    assert_eq!(again["error"]["code"], "E_APPROVAL_DENIED", "{again}");
    assert_eq!(again["error"]["request_id"], reported["request_id"], "{again}");
    // A different form may ask.
    prepare["fields"][0]["value"] = json!("fixture@example.net");
    commit["confirmation_id"] =
        client.call("adl_prepare_form", prepare.clone())["confirmation_id"].clone();
    let cancelled_task = start_commit_task(&mut client, &commit);
    let cancelled = client.call(
        "adl_task",
        json!({"task_id":cancelled_task,"command":"cancel"}),
    );
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    *decision.lock().unwrap() = "approved";
    let prevented = client.call("adl_act", commit.clone());
    assert!(
        matches!(
            prevented["error"]["code"].as_str(),
            Some("E_CANCELLED" | "E_STALE_STATE")
        ),
        "{prevented}"
    );
    assert!(requests.lock().unwrap().is_empty());
    *decision.lock().unwrap() = "pending";
    commit["confirmation_id"] = client.call("adl_prepare_form", prepare)["confirmation_id"].clone();
    let approved_task = start_commit_task(&mut client, &commit);
    let approve_decision = Arc::clone(&decision);
    let approve = thread::spawn(move || {
        thread::sleep(Duration::from_millis(160));
        *approve_decision.lock().unwrap() = "approved";
    });
    let approved = client.call("adl_approvals", json!({"session_id":id,"wait_ms":3000}));
    approve.join().unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["confirmation_id"], commit["confirmation_id"]);
    assert!(approved.get("timed_out").is_none());
    assert!(requests.lock().unwrap().is_empty());
    let still_blocked = client.call("adl_task", json!({"task_id":approved_task}));
    assert_eq!(still_blocked["status"], "blocked_on_approval");
    assert_eq!(still_blocked["next_step_index"], 0);
    let applied = client.call("adl_act", commit.clone());
    assert_eq!(applied["status"], "sent", "{applied}");
    assert_eq!(applied["result"]["http_status"], 200);
    let receipt = client.call("adl_approvals", json!({"request_id":commit["confirmation_id"],"session_id":id}));
    let receipt = &receipt["requests"][0];
    assert_eq!(receipt["status"], "consumed");
    assert_eq!(receipt["revision"], applied["revision"]);
    assert_eq!(receipt["sent"], true);
    assert_eq!(receipt["response_status"], 200);
    let ready = await_task(&mut client, &approved_task, &["ready_to_resume", "failed"]);
    assert_eq!(ready["status"], "ready_to_resume", "{ready}");
    assert_eq!(ready["next_step_index"], 1);
    assert!(ready.get("pending_request_id").is_none());
    assert_eq!(ready["results"][0]["status"], "completed");
    assert_eq!(ready["results"][0]["result"]["http_status"], 200);
    assert_eq!(ready["results"][1]["status"], "not_executed");
    let continuation = client.call(
        "adl_execute",
        json!({
            "steps":[{"session_id":id,"action":"read_state"}],
            "expected_revisions":{(id):applied["revision"]},
        }),
    );
    let resumed = await_task(
        &mut client,
        &continuation["task_id"],
        &["completed", "failed"],
    );
    assert_eq!(resumed["status"], "completed", "{resumed}");
    assert_eq!(
        client.call("adl_act", commit)["error"]["code"],
        "E_STALE_STATE"
    );
    *decision.lock().unwrap() = "pending";
    let last = client.call("adl_prepare_form", json!({
        "session_id":id,"expected_revision":applied["revision"],"selector":forms["forms"][0]["selector"],
        "fields":[{"name":"note","value":"fixture@example.net"}],
    }));
    assert_eq!(last["status"], "pending", "{last}");
    let closed_task = start_commit_task(
        &mut client,
        &json!({"session_id":id,
        "expected_revision":applied["revision"],"action":"commit","confirmation_id":last["confirmation_id"]}),
    );
    assert_eq!(
        client.call("adl_close", json!({"session_id":id}))["closed"],
        true
    );
    let invalidated = await_task(&mut client, &closed_task, &["failed"]);
    assert_eq!(invalidated["results"][0]["error"]["code"], "E_STALE_STATE");
    assert_eq!(
        *requests.lock().unwrap(),
        [(
            "POST /submit?mode=fixture HTTP/1.1".into(),
            b"note=fixture%40example.net".to_vec()
        )]
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn managed_click_holds_json_until_mcp_approval_and_preserves_task_outcomes() {
    use std::sync::{Arc, Mutex};

    const EPOCH: &str = "11111111-1111-4111-8111-111111111111";
    const BODY: &str = r#"{"note":"確認","password":"fixture-do-not-display"}"#;
    let executable = std::path::PathBuf::from(
        std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap(),
    );
    let posts = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&posts);
    let site = HttpFixture::start(move |head, body| {
        let request = head.lines().next().unwrap();
        if request.starts_with("POST ") {
            received.lock().unwrap().push((request.to_owned(), body.to_vec()));
            return ("text/plain", b"fixture acknowledged JSON".to_vec());
        }
        let page = r##"
            <!doctype html><button id="update" type="button">Update local</button>
            <button id="ambiguous" type="button">Check payload</button>
            <p id="result">ready</p><p id="count">ambiguous clicks: 0</p>
            <script>
            const result = document.querySelector("#result");
            document.querySelector("#update").onclick = () => {
                result.textContent = "awaiting network";
                fetch("/save?kind=fixture", {
                    method:"POST", headers:{"Content-Type":"application/json"}, body: PAYLOAD,
                }).then(response => response.text()).then(
                    text => { result.textContent = text; },
                    () => { result.textContent = "renderer canceled JSON"; },
                );
            };
            let ambiguousClicks = 0;
            document.querySelector("#ambiguous").onclick = () => {
                document.querySelector("#count").textContent =
                    "ambiguous clicks: " + ++ambiguousClicks;
                fetch("/ambiguous", {method:"POST",headers:{"Content-Type":"application/json"},
                    body:'{"duplicate":1,"duplicate":2}',
                }).catch(() => { result.textContent = "renderer canceled ambiguous JSON"; });
            };
            </script>"##
            .replace("PAYLOAD", &json!(BODY).to_string());
        ("text/html; charset=utf-8", page.into_bytes())
    });

    let token = "T".repeat(43);
    let authorization = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let decision = Arc::new(Mutex::new("pending"));
    let broker_decision = Arc::clone(&decision);
    let mut entry = Value::Null;
    let broker = HttpFixture::start(move |head, body| {
        assert!(head.to_ascii_lowercase().contains(&authorization));
        let request = head.lines().next().unwrap();
        let mut decision = broker_decision.lock().unwrap();
        if request.starts_with("POST /v1/requests ") {
            entry = serde_json::from_slice(body).unwrap();
            assert_eq!(entry["control_epoch"], EPOCH);
            assert_eq!(entry["summary"]["action"], "send_request");
            assert_eq!(entry["summary"]["surface"], "browser");
            assert_eq!(entry["summary"]["target"], "POST /save");
            assert_eq!(entry["summary"]["risk"], "credential");
            assert_eq!(entry["summary"]["details"][0], r#"Query "kind" = "fixture""#);
            assert_eq!(
                entry["summary"]["details"][1],
                r#"Body (application/json): {"note":"確認","password":"[secret, 22 characters]"}"#
            );
            assert!(!entry.to_string().contains("fixture-do-not-display"));
            *decision = "pending";
        }
        let consume = request.starts_with("DELETE ") && *decision == "approved";
        if consume {
            *decision = "consumed";
        }
        ("application/json", json!({
            "v":1,"request_id":entry["request_id"],"binding":entry["binding"],
            "expires_at":entry["expires_at"],"status":*decision,"consumed_now":consume,
        }).to_string().into_bytes())
    });

    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, EPOCH);
    create_managed_descriptor(&descriptor, &json!({
        "schemaVersion":2,"enabled":true,"owner":"fixture","generation":"g1","cwd":dir.path(),
        "env":{"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":EPOCH,
            "ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":EPOCH,
            "ADL_BROWSER_EXECUTABLE":executable,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
            "ADL_MCP_PERMISSIONS":json!({
                "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask",
            }).to_string()},
    }));
    let mut client = Client::launch(&[OsStr::new("--managed"), descriptor.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap();
    let discover_button = |client: &mut Client, name: &str| {
        let live = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
        let target = live["elements"].as_array().unwrap().iter()
            .find(|elem| elem["name"] == name).unwrap();
        json!({"action":"click","session_id":session,
            "element_id":target["id"],"expected_revision":live["revision"]})
    };
    let discover_click = |client: &mut Client| discover_button(client, "Update local");
    let read_receipt = |client: &mut Client, request: &Value| {
        client.call("adl_approvals", json!({"request_id":request,"session_id":session}))
    };
    let wait_for_renderer = |client: &mut Client, expected: &str| {
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            let page = client.call("adl_observe", json!({"session_id":session}));
            if page.to_string().contains(expected) {
                break;
            }
            assert!(Instant::now() < until, "{expected:?} did not render: {page}");
            thread::sleep(Duration::from_millis(25));
        }
    };
    let commit = |request: &Value, revision: &Value| {
        json!({"action":"commit","session_id":session,
            "confirmation_id":request,"expected_revision":revision})
    };

    let ambiguous = discover_button(&mut client, "Check payload");
    let click_result = client.call("adl_act", ambiguous.clone());
    assert_eq!(click_result["error"]["code"], "E_ACTION_UNCERTAIN", "{click_result}");
    assert_eq!(click_result["error"]["may_have_executed"], true);
    assert_eq!(click_result["error"]["retryable"], false);
    assert_eq!(client.call("adl_act", ambiguous)["error"]["code"], "E_STALE_STATE");
    wait_for_renderer(&mut client, "renderer canceled ambiguous JSON");
    wait_for_renderer(&mut client, "ambiguous clicks: 1");
    assert!(posts.lock().unwrap().is_empty());

    for status in ["expired"] {
        let click = discover_click(&mut client);
        let pending = client.call("adl_act", click);
        if pending["status"] != "pending" {
            let state = client.call("adl_observe", json!({"session_id":session}));
            panic!("expected pending: {pending}, rendered browser: {state}");
        }
        assert_eq!(pending["preview"]["body_bytes"], BODY.len());
        assert!(!pending.to_string().contains("fixture-do-not-display"));
        assert!(posts.lock().unwrap().is_empty());
        *decision.lock().unwrap() = status;
        let id = &pending["request_id"];
        assert_eq!(read_receipt(&mut client, id)["requests"][0]["status"], status);
        let replay = client.call("adl_act", commit(id, &pending["revision"]));
        assert_eq!(replay["error"]["code"], "E_STALE_STATE", "{replay}");
        wait_for_renderer(&mut client, "renderer canceled JSON");
    }
    assert!(posts.lock().unwrap().is_empty());

    let start_task = |client: &mut Client| {
        let action = discover_click(client);
        let submitted = client.call("adl_execute", json!({
            "expected_revisions":{(session):action["expected_revision"]},
            "steps":[action,{"action":"read_state","session_id":session}],
        }));
        assert_eq!(submitted["ok"], true, "{submitted}");
        let task = await_task(client, &submitted["task_id"], &["blocked_on_approval", "failed"]);
        assert_eq!(task["status"], "blocked_on_approval", "{task}");
        let receipt = read_receipt(client, &task["pending_request_id"]);
        let revision = receipt["requests"][0]["revision"].clone();
        (task, revision)
    };
    let (withdrawn, revision) = start_task(&mut client);
    let cancelled = client.call("adl_task", json!({
        "task_id":withdrawn["task_id"],"command":"cancel"
    }));
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    *decision.lock().unwrap() = "approved";
    let prohibited = client.call("adl_act", commit(&withdrawn["pending_request_id"], &revision));
    assert!(matches!(prohibited["error"]["code"].as_str(),
        Some("E_CANCELLED" | "E_STALE_STATE")), "{prohibited}");
    wait_for_renderer(&mut client, "renderer canceled JSON");
    assert!(posts.lock().unwrap().is_empty());

    let (task, revision) = start_task(&mut client);
    let id = &task["pending_request_id"];
    let same_commit = commit(id, &revision);
    let early = client.call("adl_act", same_commit.clone());
    assert_eq!(early["status"], "pending", "{early}");
    *decision.lock().unwrap() = "approved";
    assert_eq!(read_receipt(&mut client, id)["requests"][0]["status"], "approved");
    assert!(posts.lock().unwrap().is_empty());
    let sent = client.call("adl_act", same_commit.clone());
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200);
    let receipt = read_receipt(&mut client, id);
    assert_eq!(receipt["requests"][0]["status"], "consumed");
    assert_eq!(receipt["requests"][0]["sent"], true);
    let ready = await_task(&mut client, &task["task_id"], &["ready_to_resume", "failed"]);
    assert_eq!(ready["status"], "ready_to_resume", "{ready}");
    assert_eq!(ready["results"][1]["status"], "not_executed");
    assert_eq!(client.call("adl_act", same_commit)["error"]["code"], "E_STALE_STATE");
    wait_for_renderer(&mut client, "fixture acknowledged JSON");
    assert_eq!(*posts.lock().unwrap(), [(
        "POST /save?kind=fixture HTTP/1.1".to_owned(), BODY.as_bytes().to_vec(),
    )]);

    // A human's denial is final for that exact write: retried, it is refused with the denied
    // request's id and asks nobody; nothing is sent.
    *decision.lock().unwrap() = "pending";
    let click = discover_click(&mut client);
    let pending = client.call("adl_act", click);
    assert_eq!(pending["status"], "pending", "{pending}");
    *decision.lock().unwrap() = "denied";
    let id = &pending["request_id"];
    assert_eq!(read_receipt(&mut client, id)["requests"][0]["status"], "denied");
    let replay = client.call("adl_act", commit(id, &pending["revision"]));
    assert_eq!(replay["error"]["code"], "E_STALE_STATE", "{replay}");
    let retry = discover_click(&mut client);
    let refused = client.call("adl_act", retry);
    assert_eq!(refused["error"]["code"], "E_APPROVAL_DENIED", "{refused}");
    assert_eq!(refused["error"]["request_id"], *id, "{refused}");
    assert_eq!(posts.lock().unwrap().len(), 1);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn managed_browser_approves_exact_put_patch_and_delete() {
    use std::sync::{Arc, Mutex};

    const EPOCH: &str = "11111111-1111-4111-8111-111111111111";
    const FORM: &str = "application/x-www-form-urlencoded;charset=UTF-8";
    const TEXT: &str = "text/plain;charset=UTF-8";
    const PAGE: &str = r##"<!doctype html>
        <button type="button" id="form">Update preference</button>
        <button type="button" id="text">Record note</button>
        <button type="button" id="json">Record structured note</button>
        <button type="button" id="empty">Adjust selection</button>
        <p id="status">ready</p>
        <script>
        const result = document.querySelector("#status");
        const submit = (button, method, body) => {
            document.querySelector("#" + button).onclick = () => {
                result.textContent = "awaiting " + method;
                fetch("/write-" + button, {method, body}).then(response => response.text()).then(
                    text => { result.textContent = text; },
                    () => { result.textContent = "blocked " + method; }
                );
            };
        };
        submit("form", "PUT", new URLSearchParams([
            ["note", "first choice"], ["password", "fixture-secret"], ["note", "確認"]
        ]));
        submit("text", "PATCH", "state=完了\nphone: 1234567890");
        submit("json", "PATCH", '\uFEFF{"password":"fixture-secret-in-text","note":"確認"}');
        submit("empty", "DELETE");
        </script>"##;

    let executable = std::path::PathBuf::from(
        std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap(),
    );
    let sent = Arc::new(Mutex::new(Vec::new()));
    let received = sent.clone();
    let site = HttpFixture::start(move |headers, body| {
        let request = headers.lines().next().unwrap();
        if request.starts_with("GET ") {
            return ("text/html; charset=utf-8", PAGE.as_bytes().to_vec());
        }
        let media = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-type").then(|| value.trim().to_owned())
        });
        received.lock().unwrap().push((request.to_owned(), media, body.to_vec()));
        ("text/plain", format!("renderer received {}", request.split(' ').next().unwrap()).into_bytes())
    });

    let token = "T".repeat(43);
    let authorization = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let approval = Arc::new(Mutex::new("pending"));
    let decision = approval.clone();
    let mut entry = Value::Null;
    let broker = HttpFixture::start(move |headers, body| {
        assert!(headers.to_ascii_lowercase().contains(&authorization));
        let request = headers.lines().next().unwrap();
        let mut state = decision.lock().unwrap();
        if request.starts_with("POST /v1/requests ") {
            entry = serde_json::from_slice(body).unwrap();
            assert_eq!(entry["control_epoch"], EPOCH);
            let summary = &entry["summary"];
            assert_eq!(summary["action"], "send_request");
            let details = &summary["details"];
            match summary["target"].as_str().unwrap() {
                "PUT /write-form" => {
                    assert_eq!(summary["risk"], "credential");
                    assert_eq!(details, &json!([
                        format!("Body ({FORM})"),
                        r#"Field "note" = "first choice""#,
                        r#"Field "password" = "[secret, 14 characters]""#,
                        r#"Field "note" = "確認""#,
                    ]));
                }
                "PATCH /write-text" => {
                    assert_eq!(summary["risk"], "credential");
                    let line = details[0].as_str().unwrap();
                    assert!(line.starts_with(&format!("Body ({TEXT})")));
                    assert!(line.contains("完了") && line.contains("[redacted]"));
                    assert!(!line.contains("1234567890"));
                }
                "PATCH /write-json" => {
                    assert_eq!(summary["risk"], "credential");
                    assert_eq!(details[0], format!(
                        r#"Body ({TEXT}): {{"password":"[secret, 22 characters]","note":"確認"}}"#
                    ));
                    assert!(!summary.to_string().contains("fixture-secret-in-text"));
                }
                "DELETE /write-empty" => assert_eq!(details, &json!(["(no body)"])),
                other => panic!("unexpected approval target {other}"),
            }
            *state = "pending";
        }
        let consume = request.starts_with("DELETE ") && *state == "approved";
        if consume {
            *state = "consumed";
        }
        ("application/json", json!({
            "v":1,"request_id":entry["request_id"],"binding":entry["binding"],
            "expires_at":entry["expires_at"],"status":*state,"consumed_now":consume,
        }).to_string().into_bytes())
    });

    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, EPOCH);
    create_managed_descriptor(&descriptor, &json!({
        "schemaVersion":2,"enabled":true,"owner":"fixture","generation":"g1","cwd":dir.path(),
        "env":{"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":EPOCH,
            "ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":EPOCH,
            "ADL_BROWSER_EXECUTABLE":executable,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
            "ADL_MCP_PERMISSIONS":json!({
                "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask",
            }).to_string()},
    }));
    let mut client = Client::launch(&[OsStr::new("--managed"), descriptor.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap();
    let cases = [
        ("Update preference", "PUT", "/write-form", Some(FORM),
            b"note=first+choice&password=fixture-secret&note=%E7%A2%BA%E8%AA%8D".as_slice()),
        ("Record note", "PATCH", "/write-text", Some(TEXT), "state=完了\nphone: 1234567890".as_bytes()),
        ("Record structured note", "PATCH", "/write-json", Some(TEXT),
            concat!("\u{feff}", r#"{"password":"fixture-secret-in-text","note":"確認"}"#).as_bytes()),
        ("Adjust selection", "DELETE", "/write-empty", None, b"".as_slice()),
    ];
    for (index, (label, method, path, mime, body)) in cases.into_iter().enumerate() {
        let observed = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
        let button = observed["elements"].as_array().unwrap().iter()
            .find(|element| element["name"] == label).unwrap();
        let pending = client.call("adl_act", json!({"session_id":session,"action":"click",
            "expected_revision":observed["revision"],"element_id":button["id"]}));
        assert_eq!(pending["status"], "pending", "{method} {pending}");
        assert_eq!(pending["preview"]["target"], format!("{method} {path}"));
        assert_eq!(pending["preview"]["content_type"], json!(mime));
        assert_eq!(pending["preview"]["body_bytes"], body.len());
        let commit = json!({"session_id":session,"action":"commit",
            "expected_revision":pending["revision"],"confirmation_id":pending["confirmation_id"]});
        assert_eq!(client.call("adl_act", commit.clone())["status"], "pending");
        assert_eq!(sent.lock().unwrap().len(), index);
        *approval.lock().unwrap() = "approved";
        let response = client.call("adl_act", commit.clone());
        assert_eq!(response["result"]["http_status"], 200, "{method} {response}");
        assert_eq!(client.call("adl_act", commit)["error"]["code"], "E_STALE_STATE");
        let expected = format!("renderer received {method}");
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            let result = client.call("adl_observe", json!({"session_id":session}));
            if result.to_string().contains(&expected) {
                break;
            }
            assert!(Instant::now() < until, "{method} result was not visible: {result}");
            thread::sleep(Duration::from_millis(25));
        }
        let requests = sent.lock().unwrap();
        assert_eq!(requests.len(), index + 1);
        assert_eq!(requests[index], (
            format!("{method} {path} HTTP/1.1"), mime.map(str::to_owned), body.to_vec()
        ));
    }
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_site_grants_offer_only_eligible_writes_and_use_each_ticket_once() {
    use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};

    const EPOCH: &str = "11111111-1111-4111-8111-111111111111";
    const PAGE: &str = r##"<!doctype html>
        <button id="ordinary" type="button">Update preferences</button>
        <button id="note" type="button">Record note</button>
        <button id="money" type="button">Adjust selection</button>
        <p id="status">ready</p><script>
          const statusLine = document.querySelector("#status");
          let sequence = 0;
          const bind = (id, path, body) => {
            document.getElementById(id).onclick = () => {
              const attempt = ++sequence;
              statusLine.textContent = "awaiting " + attempt;
              fetch(path, {method: "POST", headers: {"Content-Type":"application/json"}, body})
                .then(response => response.text()).then(
                  text => { statusLine.textContent = text + " " + attempt; },
                  () => { statusLine.textContent = "request blocked " + attempt; }
                );
            };
          };
          bind("ordinary", "/write", '{"preference":"daily"}');
          bind("note", "/write-private", '{"password":"fixture-private"}');
          bind("money", "/checkout", '{"preference":"daily"}');
        </script>"##;
    let executable = std::path::PathBuf::from(
        std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap(),
    );
    let writes = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&writes);
    let site = HttpFixture::start(move |headers, body| {
        let request = headers.lines().next().unwrap();
        if request.starts_with("GET ") {
            ("text/html; charset=utf-8", PAGE.as_bytes().to_vec())
        } else {
            received.lock().unwrap().push((request.to_owned(), body.to_vec()));
            ("text/plain", b"renderer received preference".to_vec())
        }
    });
    let token = "T".repeat(43);
    let auth = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let mode = Arc::new(Mutex::new("one_pending"));
    let broker_mode = mode.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let broker_reads = reads.clone();
    let consumes = Arc::new(AtomicUsize::new(0));
    let broker_consumes = consumes.clone();
    let origin = site.origin.clone();
    let mut entry = Value::Null;
    let mut consumed = false;
    let broker = HttpFixture::start(move |headers, body| {
        assert!(headers.to_ascii_lowercase().contains(&auth));
        let request = headers.lines().next().unwrap();
        let scenario = *broker_mode.lock().unwrap();
        if request.starts_with("POST /v1/requests ") {
            entry = serde_json::from_slice(body).unwrap();
            consumed = false;
            let summary = &entry["summary"];
            assert_eq!(summary["action"], "send_request");
            match summary["target"].as_str().unwrap() {
                "POST /write" => assert_eq!(summary["grant"],
                    json!({"scope":"site_writes","origin":origin})),
                "POST /checkout" | "POST /write-private" => assert!(summary.get("grant").is_none()),
                other => panic!("unexpected target {other}"),
            }
        } else {
            assert!(request.contains(entry["request_id"].as_str().unwrap()));
        }
        if request.starts_with("GET ") {
            broker_reads.fetch_add(1, Ordering::AcqRel);
        }
        let granted = matches!(scenario, "site_ready" | "existing" | "forged" | "revoked");
        let approved = granted || scenario == "one_ready";
        let mut consumed_now = false;
        let status = if request.starts_with("DELETE ") && scenario == "revoked" {
            "invalidated"
        } else {
            if request.starts_with("DELETE ") && approved && !consumed {
                consumed = true;
                consumed_now = true;
                broker_consumes.fetch_add(1, Ordering::AcqRel);
            }
            if consumed { "consumed" } else if approved { "approved" } else { "pending" }
        };
        let mut reply = json!({"v":1,"request_id":entry["request_id"],"binding":entry["binding"],
            "expires_at":entry["expires_at"],"status":status,"consumed_now":consumed_now});
        if granted {
            reply["granted"] = json!("site_writes");
        }
        ("application/json", reply.to_string().into_bytes())
    });

    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, EPOCH);
    create_managed_descriptor(&descriptor, &json!({
        "schemaVersion":2,"enabled":true,"owner":"fixture","generation":"g1","cwd":dir.path(),
        "env":{"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":EPOCH,
            "ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":EPOCH,
            "ADL_BROWSER_EXECUTABLE":executable,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
            "ADL_MCP_PERMISSIONS":json!({
                "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask",
            }).to_string()},
    }));
    let mut client = Client::launch(&[OsStr::new("--managed"), descriptor.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap();
    let click = |client: &mut Client, label| {
        let page = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
        let item = page["elements"].as_array().unwrap().iter()
            .find(|element| element["name"] == label).unwrap();
        client.call("adl_act", json!({"session_id":session,"action":"click",
            "element_id":item["id"],"expected_revision":page["revision"]}))
    };
    let commit = |pending: &Value| json!({"session_id":session,"action":"commit",
        "expected_revision":pending["revision"],"confirmation_id":pending["confirmation_id"]});
    let receipt = |client: &mut Client, id| client.call("adl_approvals",
        json!({"session_id":session,"request_id":id}))["requests"][0].clone();
    let wait_for_page = |client: &mut Client, expected: &str| {
        let until = Instant::now() + Duration::from_secs(6);
        loop {
            let page = client.call("adl_observe", json!({"session_id":session}));
            if page.to_string().contains(expected) {
                return;
            }
            assert!(Instant::now() < until, "renderer did not show {expected:?}: {page}");
            thread::sleep(Duration::from_millis(25));
        }
    };

    let ordinary = "Update preferences";
    let first = click(&mut client, ordinary);
    assert_eq!(first["status"], "pending", "{first}");
    *mode.lock().unwrap() = "one_ready";
    let before = reads.load(Ordering::Acquire);
    let until = Instant::now() + Duration::from_secs(5);
    while reads.load(Ordering::Acquire) < before + 2 {
        assert!(Instant::now() < until, "native approval watcher did not poll");
        thread::sleep(Duration::from_millis(25));
    }
    assert!(writes.lock().unwrap().is_empty());
    assert_eq!(consumes.load(Ordering::Acquire), 0);
    let approved_once = client.call("adl_act", commit(&first));
    assert_eq!(approved_once["status"], "sent", "{approved_once}");
    assert!(approved_once.get("granted").is_none());
    wait_for_page(&mut client, "renderer received preference 1");

    *mode.lock().unwrap() = "site_pending";
    let issued = click(&mut client, ordinary);
    assert_eq!(issued["status"], "pending", "{issued}");
    assert_eq!(writes.lock().unwrap().len(), 1);
    *mode.lock().unwrap() = "site_ready";
    let until = Instant::now() + Duration::from_secs(8);
    while writes.lock().unwrap().len() < 2 {
        assert!(Instant::now() < until, "modal site grant never released");
        thread::sleep(Duration::from_millis(25));
    }
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let state = receipt(&mut client, &issued["request_id"]);
        if state["status"] == "consumed" {
            assert_eq!(state["granted"], "site_writes");
            assert_eq!(state["sent"], true);
            break;
        }
        assert!(Instant::now() < until, "missing site-grant receipt: {state}");
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(client.call("adl_act", commit(&issued))["error"]["code"], "E_STALE_STATE");
    wait_for_page(&mut client, "renderer received preference 2");

    *mode.lock().unwrap() = "existing";
    let automatic = click(&mut client, ordinary);
    assert_eq!(automatic["status"], "sent", "{automatic}");
    assert_eq!(automatic["granted"], "site_writes");
    assert_eq!(receipt(&mut client, &automatic["request_id"])["granted"], "site_writes");
    assert_eq!(client.call("adl_act", commit(&automatic))["error"]["code"], "E_STALE_STATE");
    wait_for_page(&mut client, "renderer received preference 3");

    *mode.lock().unwrap() = "revoked";
    let revoked = click(&mut client, ordinary);
    assert_eq!(revoked["error"]["code"], "E_ACTION_UNCERTAIN", "{revoked}");
    wait_for_page(&mut client, "request blocked 4");
    *mode.lock().unwrap() = "forged";
    for (label, settled) in [("Record note", "request blocked 5"), ("Adjust selection", "request blocked 6")] {
        let forged = click(&mut client, label);
        assert_eq!(forged["error"]["code"], "E_ACTION_UNCERTAIN", "{label}: {forged}");
        wait_for_page(&mut client, settled);
    }
    assert_eq!(consumes.load(Ordering::Acquire), 3);
    assert_eq!(*writes.lock().unwrap(), vec![(
        "POST /write HTTP/1.1".to_owned(), br#"{"preference":"daily"}"#.to_vec()
    ); 3]);
}

#[test]
fn compatibility_configuration_keeps_named_read_only_browser_grants() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("compatibility.json");
    std::fs::write(
        &config,
        json!({
            "allowedOrigins": ["https://example.com", "https://outside.example.com"],
            "restrictTargets": true,
            "maxSessions": 2,
            "browserTargets": [{
                "id": "docs",
                "label": "Documentation",
                "url": "https://example.com/docs/start",
                "classification": "PUBLIC"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--compat-config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();

    let listed = client.call("adl_targets", json!({"surface":"browser"}));
    let targets = listed["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 1, "{listed}");
    assert_eq!(targets[0]["application_id"], "docs");
    assert_eq!(targets[0]["origin"], "https://example.com");
    assert_eq!(targets[0]["name"], "Documentation");
    assert_eq!(targets[0]["read_only"], true);
    assert!(targets[0].get("url").is_none(), "{listed}");
    assert_eq!(
        client.call("adl_capabilities", json!({}))["limits"]["max_sessions"],
        2
    );

    let denied = client.call("adl_open", json!({"url":"https://outside.example.com/"}));
    assert_eq!(denied["error"]["code"], "E_POLICY_DENIED", "{denied}");
    let conflict = client.call(
        "adl_observe",
        json!({"session_id":"missing","byte_budget":2048,"token_budget":512}),
    );
    assert_eq!(conflict["error"]["code"], "E_INVALID_ARGUMENT", "{conflict}");
}

#[test]
fn compatibility_audit_path_is_relative_to_the_configuration_file() {
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy");
    std::fs::create_dir(&policy).unwrap();
    let config = policy.join("compatibility.json");
    std::fs::write(&config, br#"{"auditPath":"history/audit.jsonl"}"#).unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--compat-config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();
    assert_eq!(std::fs::read(policy.join("history/audit.jsonl")).unwrap(), b"");
    assert!(!directory.path().join("history").exists());
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn compatibility_startup_timeout_cancels_open_without_a_published_session() {
    let fixture = HttpFixture::start(|_, _| {
        thread::sleep(Duration::from_millis(900));
        ("text/html", b"<!doctype html><main>Delayed startup fixture</main>".to_vec())
    });
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("legacy.json");
    std::fs::write(&policy, json!({
        "allowLoopback":true,"allowedOrigins":[fixture.origin],"maxSessions":1,
        "startupTimeoutMs":100,"actionTimeoutMs":5000,
        "browserTargets":[{"id":"slow","label":"Slow", "classification":"PUBLIC","url":fixture.origin}],
    }).to_string()).unwrap();
    let executable = std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap();
    let mut client = Client::launch_wait_with_browser(
        &[OsStr::new("--config"), policy.as_os_str()], directory.path(), None, Some(&executable),
    );
    client.initialize();
    for _ in 0..2 {
        let result = client.call("adl_open", json!({"target_id":"slow"}));
        assert_eq!(result["error"]["code"], "E_TIMEOUT", "{result}");
        let sessions = client.call("adl_sessions", json!({}));
        assert_eq!(sessions["sessions"], json!([]), "{sessions}");
    }
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn compatibility_browser_selectors_and_audit_use_the_live_target() {
    let fixture = HttpFixture::start(|headers, _| {
        let html = if headers.starts_with("GET /destination ") {
            "<!doctype html><title>Destination</title><link rel=\"icon\" href=\"data:,\"><main>Destination reached</main>"
        } else {
            r##"<!doctype html><title>Restricted local controls</title>
                <link rel="icon" href="data:,">
                <label for="query">Search docs</label><input id="query" class="allowed" type="search">
                <button type="button" id="ordinary">Ordinary button</button>
                <button type="button" class="duplicate">Duplicate one</button>
                <button type="button" class="duplicate">Duplicate two</button>
                <button type="button" id="consequential" name="delete-account">Review item</button>
                <label for="billing">送信の設定</label><input id="billing">
                <label for="safe-name">APIToken</label><input aria-label="Search options" id="safe-name">
                <button type="button" id="toggle">Change controls</button>
                <button type="button" id="hover-info">Show information</button>
                <input id="caret" aria-label="Title editor" value="abcdef" tabindex="1">
                <input id="next-caret" aria-label="Next editor" tabindex="2">
                <a id="destination" href="/destination" tabindex="3">Open destination</a>
                <a id="blocked-hover" href="/destination?op=delete">Review destination</a>
                <a id="stay" href="/destination">Remain on this page</a>
                <a id="action-link" href="/destination">Delete account</a>
                <a id="private-link" href="/destination" title="password">Private destination</a>
                <p id="state">Waiting for input</p>
                <p id="receipt"></p>
                <script>
                    const input = document.getElementById('query');
                    const caret = document.querySelector('#caret');
                    caret.focus();
                    caret.setSelectionRange(3, 3);
                    document.querySelector('#hover-info').addEventListener('mouseenter', event => {
                        if (event.isTrusted) receipt.textContent = 'Trusted hover';
                    });
                    document.querySelector('#destination').addEventListener('mouseenter', event => {
                        if (event.isTrusted) receipt.textContent = 'Trusted link hover';
                    });
                    document.querySelector('#destination').addEventListener('click', event => {
                        if (event.isTrusted) {
                            event.preventDefault();
                            receipt.textContent = 'Trusted link key prevented';
                        }
                    });
                    caret.addEventListener('keyup', event => {
                        receipt.textContent = 'Key ' + event.key + ' caret=' + caret.selectionStart + ' trusted=' + event.isTrusted;
                    });
                    document.querySelector('#next-caret').addEventListener('keyup', event => {
                        receipt.textContent = 'Successor key ' + event.key + ' trusted=' + event.isTrusted;
                    });
                    document.querySelector('#stay').addEventListener('click', event => {
                        event.preventDefault();
                        receipt.textContent = 'Canceled actual click';
                    });
                    input.addEventListener('input', () => {
                        document.getElementById('state').textContent = 'Entered ' + input.value.length;
                    });
                    document.getElementById('toggle').addEventListener('click', () => input.className = '');
                </script>"##
        };
        ("text/html; charset=utf-8", html.as_bytes().to_vec())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("compatibility.json");
    let log = directory.path().join("history/audit.jsonl");
    std::fs::write(&config, json!({
        "allowLoopback": true,
        "allowedOrigins": [fixture.origin],
        "auditPath": "history/audit.jsonl",
        "browserTargets": [{
            "id":"docs", "label":"Docs", "url":fixture.origin, "classification":"PUBLIC",
            "controls":[
                {"selector":"#query.allowed", "actions":["fill"]},
                {"selector":".duplicate", "actions":["click"]},
                {"selector":"#consequential", "actions":["click"]},
                {"selector":"#billing", "actions":["fill"]},
                {"selector":"#safe-name", "actions":["fill"]},
                {"selector":"#toggle", "actions":["click"]},
                {"selector":"#hover-info", "actions":["hover"]},
                {"selector":"#caret", "actions":["press"]},
                {"selector":"#next-caret", "actions":["press"]},
                {"selector":"#destination", "actions":["click","hover","press"]},
                {"selector":"#blocked-hover", "actions":["hover"]},
                {"selector":"#stay", "actions":["click"]},
                {"selector":"#action-link", "actions":["click"]},
                {"selector":"#private-link", "actions":["click"]}
            ]
        }, {
            "id":"ungranted", "label":"Ungranted", "url":format!("{}/ungranted", fixture.origin),
            "classification":"PUBLIC"
        }]
    }).to_string()).unwrap();
    let executable = std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap();
    let mut client = Client::launch_wait_with_browser(
        &[OsStr::new("--compat-config"), config.as_os_str()],
        directory.path(),
        None,
        Some(&executable),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"target_id":"docs"}));
    assert_eq!(opened["ok"], true, "{opened}");
    let capabilities = opened["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("hover")) && capabilities.contains(&json!("press")));
    assert_eq!(opened["trusted_click"], false, "{opened}");
    let ungranted = client.call("adl_open", json!({"target_id":"ungranted"}));
    assert_eq!(ungranted["read_only"], true, "{ungranted}");
    for view in ["semantic", "document"] {
        let observed = client.call("adl_observe", json!({"session_id":ungranted["session_id"],"view":view}));
        assert_eq!(observed["read_only"], true, "{observed}");
        if view == "semantic" {
            assert!(observed["elements"].as_array().unwrap().iter().all(|row| row["actions"] == json!([])), "{observed}");
        }
    }
    let closed = client.call("adl_close", json!({"session_id":ungranted["session_id"]}));
    assert_eq!(closed["ok"], true, "{closed}");
    let session = &opened["session_id"];
    let action = |client: &mut Client, name: &str, operation: &str, value: Option<&str>| {
        let live = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
        let target = live["elements"].as_array().unwrap().iter()
            .find(|element| element["name"] == name).unwrap_or_else(|| panic!("{name}: {live}"));
        let mut args = json!({"session_id":session,"action":operation,
            "element_id":target["id"],"expected_revision":live["revision"]});
        if let Some(value) = value {
            args["value"] = json!(value);
        }
        client.call("adl_act", args)
    };
    let uncovered = action(&mut client, "Ordinary button", "hover", None);
    assert_eq!(uncovered["error"]["code"], "E_APPROVAL_REQUIRED", "{uncovered}");
    let hovered = action(&mut client, "Show information", "hover", None);
    assert_eq!(hovered["status"], "applied", "{hovered}");
    let document = |client: &mut Client| client.call("adl_observe", json!({"session_id":session}));
    assert!(document(&mut client).to_string().contains("Trusted hover"));
    let blocked_link = action(&mut client, "Review destination", "hover", None);
    assert_eq!(blocked_link["error"]["code"], "E_POLICY_DENIED", "{blocked_link}");
    let hovered_link = action(&mut client, "Open destination", "hover", None);
    assert_eq!(hovered_link["status"], "applied", "{hovered_link}");
    let receipt = document(&mut client);
    assert!(receipt.to_string().contains("Trusted link hover"));
    assert!(!receipt.to_string().contains("Destination reached"));
    let key = action(&mut client, "Title editor", "press", Some("Home"));
    assert_eq!(key["status"], "applied", "{key}");
    assert!(document(&mut client).to_string().contains("Key Home caret=0 trusted=true"));
    let key = action(&mut client, "Title editor", "press", Some("ArrowDown"));
    assert_eq!(key["status"], "applied", "{key}");
    assert!(document(&mut client).to_string().contains("Key ArrowDown caret="));
    for key in ["Enter", "Space", "Tab"] {
        let pressed = action(&mut client, "Title editor", "press", Some(key));
        assert_eq!(pressed["status"], "applied", "{key}: {pressed}");
    }
    assert!(document(&mut client).to_string().contains("Successor key Tab trusted=true"));
    for label in ["Ordinary button", "Duplicate one", "Review item"] {
        let denied = action(&mut client, label, "click", None);
        assert_eq!(denied["error"]["code"], "E_APPROVAL_REQUIRED", "{label}: {denied}");
    }
    let denied_link = action(&mut client, "Delete account", "follow_link", None);
    assert_eq!(denied_link["error"]["code"], "E_APPROVAL_REQUIRED", "{denied_link}");
    let private = action(&mut client, "Private destination", "follow_link", None);
    assert_eq!(private["error"]["code"], "E_STALE_STATE", "{private}");
    let billing = action(&mut client, "送信の設定", "fill", Some("reserved"));
    assert_eq!(billing["error"]["code"], "E_APPROVAL_REQUIRED", "{billing}");
    let secondary = action(&mut client, "Search options", "fill", Some("reserved"));
    assert_eq!(secondary["error"]["code"], "E_PRIVACY_BLOCKED", "{secondary}");
    let recorded = action(&mut client, "Search docs", "fill", Some("fixture-private"));
    assert_eq!(recorded["status"], "applied", "{recorded}");
    let live = client.call("adl_observe", json!({"session_id":session}));
    assert!(live.to_string().contains("Entered 15"), "{live}");
    let rot = log.with_extension("old");
    std::fs::rename(&log, &rot).unwrap();
    std::fs::create_dir(&log).unwrap();
    let invalid = action(&mut client, "Search docs", "fill", Some(&"x".repeat(8000)));
    assert_eq!(invalid["error"]["code"], "E_INVALID_ARGUMENT", "{invalid}");
    let unavailable = action(&mut client, "Change controls", "click", None);
    assert_eq!(unavailable["error"]["code"], "E_INTERNAL", "{unavailable}");
    std::fs::remove_dir(&log).unwrap();
    let still_allowed = action(&mut client, "Search docs", "fill", Some("other"));
    assert_eq!(still_allowed["status"], "applied", "{still_allowed}");
    let toggle = action(&mut client, "Change controls", "click", None);
    assert_eq!(toggle["status"], "applied", "{toggle}");
    let removed = action(&mut client, "Search docs", "fill", Some("ignored"));
    assert_eq!(removed["error"]["code"], "E_APPROVAL_REQUIRED", "{removed}");
    let stayed = action(&mut client, "Remain on this page", "click", None);
    assert_eq!(stayed["status"], "applied", "{stayed}");
    assert!(document(&mut client).to_string().contains("Canceled actual click"));
    let tabbed_to_link = action(&mut client, "Next editor", "press", Some("Tab"));
    assert_eq!(tabbed_to_link["status"], "applied", "{tabbed_to_link}");
    let pressed_link = action(&mut client, "Open destination", "press", Some("Enter"));
    assert_eq!(pressed_link["status"], "applied", "{pressed_link}");
    assert!(document(&mut client).to_string().contains("Trusted link key prevented"));
    let clicked_link = action(&mut client, "Open destination", "click", None);
    assert_eq!(clicked_link["status"], "applied", "{clicked_link}");
    let arrived = client.call("adl_observe", json!({"session_id":session}));
    assert!(arrived.to_string().contains("Destination reached"), "{arrived}");
    let log = [rot, log].map(|path| std::fs::read_to_string(path).unwrap()).concat();
    assert!(!log.contains("fixture-private"));
    assert!(!log.contains(&fixture.origin));
    let rows = log.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>();
    assert_eq!(rows.iter().filter(|row| row["event"] == "action_completed").count(), 14);
    assert_eq!(rows[0]["event"], "open");
    assert!(rows.iter().any(|row| row["audit_id"] == recorded["audit_id"] && row["event"] == "action_completed"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM and ADL_NATIVE_TEST_PUBLIC_ORIGIN to test public HTTPS"]
fn native_public_https() {
    let origin = std::env::var("ADL_NATIVE_TEST_PUBLIC_ORIGIN").unwrap();
    let executable =
        std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("native.json");
    std::fs::write(
        &config,
        json!({"browserOrigins":[origin],"browserExecutable":executable,
        "browserJavaScript":true})
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let observed = client.call("adl_observe", json!({"session_id":opened["session_id"]}));
    assert!(
        observed["elements"][0]["value"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{observed}"
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_dom_actions_require_opt_in_and_published_ids() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let blocked = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&blocked);
    let fixture = HttpFixture::start(move |headers, _| {
        if headers
            .lines()
            .next()
            .is_some_and(|line| line.contains("/blocked"))
        {
            requests.fetch_add(1, Ordering::AcqRel);
        }
        ("text/html", br#"<!doctype html><title>Local DOM actions</title>
            <style>
                #source, #destination { position:absolute; top:110px; width:100px; height:80px; background:#ace }
                #source { left:20px } #destination { left:200px }
            </style>
            <label for="message">Message</label><input id="message">
            <button id="update" type="button">Update local</button>
            <p id="status">Initial value</p>
            <div id="source" draggable="true">Drag this region</div>
            <div id="destination" data-adl-drop-target>Drop here</div>
            <script>
                const message = document.querySelector('#message');
                document.querySelector('#update').addEventListener('click', () => {
                    document.querySelector('#status').textContent = 'Local click length ' + message.value.length;
                    fetch('/blocked?value=' + encodeURIComponent(message.value)).catch(() => {});
                });
                message.addEventListener('input', () => {
                    document.querySelector('#status').textContent = 'Local fill length ' + message.value.length;
                    fetch('/blocked', {method:'POST', body:message.value}).catch(() => {});
                });
                document.querySelector('#source').addEventListener('dragstart', event => {
                    event.dataTransfer.setData('text/plain', 'fixture item');
                });
                const destination = document.querySelector('#destination');
                destination.addEventListener('dragover', event => {
                    event.preventDefault();
                    if (location.pathname === '/moved-destination') {
                        document.querySelector('#status').textContent = 'Dragover handler ran';
                        destination.style.width = '105px';
                    }
                });
                destination.addEventListener('drop', event => {
                    document.querySelector('#status').textContent =
                        'Received ' + event.dataTransfer.getData('text/plain') + ' trusted=' + event.isTrusted;
                    fetch('/blocked?payload=' + encodeURIComponent(event.dataTransfer.getData('text/plain')))
                        .catch(() => {});
                });
            </script>"#.to_vec())
    });
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("native.json");
    let mut settings = json!({
        "allowLoopback":true,"browserOrigins":[fixture.origin],
        "browserJavaScript":true,"browserExecutable":std::env::var_os("ADL_NATIVE_TEST_CHROMIUM")
            .map(std::path::PathBuf::from).unwrap(),
    });
    std::fs::write(&config, settings.to_string()).unwrap();
    let args = [OsStr::new("--config"), config.as_os_str()];
    {
        let mut disabled = Client::launch(&args, dir.path());
        disabled.initialize();
        let cap = disabled.call("adl_capabilities", json!({}));
        assert!(
            !cap["adapters"]["browser"]["actions"]
                .as_array()
                .unwrap()
                .contains(&json!("click"))
        );
        assert!(
            !cap["adapters"]["browser"]["actions"]
                .as_array()
                .unwrap()
                .contains(&json!("drag"))
        );
        let denied = disabled.call("adl_act", json!({
            "session_id":"other-session","expected_revision":1,"action":"click","element_id":"sem-1",
        }));
        assert_eq!(denied["error"]["code"], "E_POLICY_DENIED", "{denied}");
    }
    settings["allowBrowserDomActions"] = json!(true);
    settings["allowBrowserHtml5Drag"] = json!(true);
    std::fs::write(&config, settings.to_string()).unwrap();
    let mut client = Client::launch(&args, dir.path());
    client.initialize();
    let open = client.call("adl_open", json!({"url":fixture.origin}));
    assert_eq!(open["ok"], true, "{open}");
    assert_eq!(open["read_only"], false);
    let session = &open["session_id"];
    let act_args = |action, target: Value, revision| json!({"session_id":session,"action":action,"element_id":target,"expected_revision":revision});
    let semantic = json!({"session_id":session,"view":"semantic"});
    let fake = client.call("adl_act", act_args("click", json!("sem-1"), 1));
    assert_eq!(fake["error"]["code"], "E_STALE_STATE", "{fake}");
    let elements = client.call("adl_observe", semantic.clone());
    let element = |name: &str| {
        elements["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|element| element["name"] == name)
            .unwrap()
    };
    assert_eq!(element("Message")["actions"], json!(["fill"]));
    assert_eq!(element("Update local")["actions"], json!(["click"]));
    let mut fill = act_args("fill", element("Message")["id"].clone(), 1);
    fill["value"] = json!("fixture text");
    let applied = client.call("adl_act", fill);
    assert_eq!(applied["revision"], 2, "{applied}");
    let obsolete = client.call(
        "adl_act",
        act_args("click", element("Update local")["id"].clone(), 2),
    );
    assert_eq!(obsolete["error"]["code"], "E_STALE_STATE", "{obsolete}");
    let observed = client.call("adl_observe", json!({"session_id":session}));
    assert!(
        observed.to_string().contains("Local fill length 12"),
        "{observed}"
    );
    assert!(!observed.to_string().contains("fixture text"), "{observed}");
    let fresh = client.call("adl_observe", semantic);
    let button = fresh["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["name"] == "Update local")
        .unwrap();
    let clicked = client.call("adl_act", act_args("click", button["id"].clone(), 2));
    assert_eq!(clicked["revision"], 3, "{clicked}");
    let observed = client.call("adl_observe", json!({"session_id":session}));
    assert!(
        observed.to_string().contains("Local click length 12"),
        "{observed}"
    );
    let observed = client.call(
        "adl_observe",
        json!({"session_id":session,"view":"semantic"}),
    );
    let find = |label: &str| {
        observed["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == label)
            .unwrap()
    };
    let source = find("Drag this region");
    let target = find("Drop here");
    assert_eq!(source["actions"], json!(["drag"]));
    assert_eq!(target["drop_target"], true);
    let drag = |destination: &Value| {
        json!({
            "session_id":session,"action":"drag","expected_revision":3,
            "source_element_id":source["id"],"target_element_id":destination,
        })
    };
    let same = client.call("adl_act", drag(&source["id"]));
    assert_eq!(same["error"]["code"], "E_INVALID_ARGUMENT");
    let missing = client.call("adl_act", drag(&json!("unobserved-target")));
    assert_eq!(missing["error"]["code"], "E_STALE_STATE");
    let dropped = client.call("adl_act", drag(&target["id"]));
    assert_eq!(dropped["revision"], 4, "{dropped}");
    let observed = client.call("adl_observe", json!({"session_id":session}));
    assert!(
        observed
            .to_string()
            .contains("Received fixture item trusted=true"),
        "{observed}"
    );
    let moved_page = client.call(
        "adl_act",
        json!({
            "session_id":session,"action":"navigate","expected_revision":4,
            "url":format!("{}/moved-destination", fixture.origin)
        }),
    );
    assert_eq!(moved_page["revision"], 5, "{moved_page}");
    let observed = client.call(
        "adl_observe",
        json!({"session_id":session,"view":"semantic"}),
    );
    let find = |label: &str| {
        observed["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == label)
            .unwrap()["id"]
            .clone()
    };
    let interrupted = client.call(
        "adl_act",
        json!({
            "session_id":session,"action":"drag","expected_revision":5,
            "source_element_id":find("Drag this region"),"target_element_id":find("Drop here"),
        }),
    );
    assert_eq!(
        interrupted["error"]["code"], "E_ACTION_UNCERTAIN",
        "{interrupted}"
    );
    let observed = client.call("adl_observe", json!({"session_id":session}));
    assert_eq!(observed["revision"], 6, "{observed}");
    assert!(
        observed.to_string().contains("Dragover handler ran"),
        "{observed}"
    );
    assert!(
        !observed.to_string().contains("Received fixture item"),
        "{observed}"
    );
    let capabilities = client.call("adl_capabilities", json!({}));
    assert!(
        !capabilities["adapters"]["browser"]["actions"]
            .as_array()
            .unwrap()
            .contains(&json!("prepare_form")),
        "{capabilities}"
    );
    assert_eq!(blocked.load(Ordering::Acquire), 0);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_trusted_click_reports_partial_input_without_retargeting() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let unexpected = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&unexpected);
    let site = HttpFixture::start(move |headers, _| {
        if headers
            .lines()
            .next()
            .is_some_and(|line| line.contains("/blocked-click"))
        {
            observed.fetch_add(1, Ordering::AcqRel);
        }
        ("text/html", br#"<!doctype html><title>Trusted pointer fixture</title>
            <style>#target {position:absolute; left:20px;top:20px;width:140px;height:50px}
              #inside {display:block} #receipt {position:absolute;top:100px}</style>
            <span id="caption">Choose item</span>
            <button id="target" type="button" aria-labelledby="caption"><span id="inside">Choose</span></button>
            <p id="receipt">Ready</p>
            <script>
              const receipt=document.querySelector('#receipt');
              const target=document.querySelector('#target');
              let down=false, up=false, lock='untested', count=0;
              target.addEventListener('pointerdown', event => {
                down=event.isTrusted;
                receipt.textContent='Original press='+down;
                if(location.pathname==='/replace') target.replaceWith(target.cloneNode(true));
                if(location.pathname==='/stable') {
                  try { Document.prototype.open.call(document); lock='reset allowed'; }
                  catch(error) { lock=error.name==='SecurityError' ? 'reset blocked' : 'unexpected error'; }
                }
              });
              document.addEventListener('pointerup',event => { if(event.target.closest('#target')) up=event.isTrusted; });
              document.addEventListener('click',event => {
                if(!event.target.closest('#target')) return;
                receipt.textContent='Clicks='+ ++count +', down='+down+', up='+up+', trusted='+event.isTrusted+', '+lock;
                fetch('/blocked-click',{method:'POST',body:'fixture'}).catch(()=>{});
              },true);
            </script>"#.to_vec())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("trusted-click.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({
            "allowLoopback":true,"browserOrigins":[site.origin],"browserExecutable":chromium,
            "browserJavaScript":true,"allowBrowserDomActions":true,"allowBrowserTrustedClick":true,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"url":format!("{}/stable",site.origin)}));
    assert_eq!(opened["trusted_click"], true, "{opened}");
    let session = &opened["session_id"];
    let locate = json!({"session_id":session,"view":"semantic",
        "locator":{"by":"role","role":"button","name":"Choose item"}});
    let click = |id: &Value, revision| {
        json!({
            "session_id":session,"expected_revision":revision,"action":"click","element_id":id,
        })
    };
    let before = client.call("adl_observe", locate.clone());
    let original = &before["elements"][0]["id"];
    let clicked = client.call("adl_act", click(original, 1));
    assert_eq!(clicked["revision"], 2, "{clicked}");
    let read = json!({"session_id":session});
    let text = client.call("adl_observe", read.clone()).to_string();
    assert!(
        text.contains("Clicks=1, down=true, up=true, trusted=true, reset blocked"),
        "{text}"
    );

    let navigated = client.call("adl_act", json!({
        "session_id":session,"action":"navigate","expected_revision":2,"url":format!("{}/replace",site.origin),
    }));
    assert_eq!(navigated["revision"], 3, "{navigated}");
    let before = client.call("adl_observe", locate);
    let old = click(&before["elements"][0]["id"], 3);
    let partial = client.call("adl_act", old.clone());
    assert_eq!(partial["error"]["code"], "E_ACTION_UNCERTAIN", "{partial}");
    let text = client.call("adl_observe", read);
    assert_eq!(text["revision"], 4, "{text}");
    assert!(text.to_string().contains("Original press=true"), "{text}");
    assert!(!text.to_string().contains("Clicks="), "{text}");
    let stale = client.call("adl_act", old);
    assert_eq!(stale["error"]["code"], "E_STALE_STATE", "{stale}");
    assert_eq!(unexpected.load(Ordering::Acquire), 0);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_hover_press_require_observed_safe_controls_and_revision() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let egress = Arc::new(AtomicUsize::new(0));
    let attempted = Arc::clone(&egress);
    let site = HttpFixture::start(move |headers, _| {
        if headers
            .lines()
            .next()
            .is_some_and(|line| line.contains("/blocked-host-input"))
        {
            attempted.fetch_add(1, Ordering::AcqRel);
        }
        ("text/html", br#"<!doctype html><title>Trusted hover and key fixture</title>
        <link rel="icon" href="data:,">
        <style>
          button, input {position:absolute;left:20px;width:140px}
          #menu {top:20px;height:45px} #leaf {display:block} #deny {top:78px}
          #edit {top:112px} #protected {top:148px}
          #pointer {position:absolute;top:180px} #keys {position:absolute;top:220px}
        </style>
        <button id="menu" type="button" aria-label="Display menu"><span id="leaf">Menu</span></button>
        <button id="deny" type="button">Delete record</button>
        <input id="edit" type="text" aria-label="Title editor" value="native">
        <input id="protected" type="password" aria-label="Hidden field">
        <p id="pointer">No pointer yet</p><p id="keys">No keys yet</p>
        <script>
          const menu=document.querySelector('#menu'), edit=document.querySelector('#edit');
          const secured=document.querySelector('#protected'), pointer=document.querySelector('#pointer');
          const keys=document.querySelector('#keys'), events=[];
          edit.focus(); edit.setSelectionRange(3,3);
          menu.addEventListener('mouseenter',e=>{pointer.textContent='Hover trusted='+e.isTrusted;
            fetch('/blocked-host-input-hover').catch(()=>{})});
          document.addEventListener('click',()=>{pointer.textContent='Unexpected click'});
          for(const type of ['keydown','keyup','keypress']){
            secured.addEventListener(type,()=>{keys.textContent='Unexpected protected key'});
            edit.addEventListener(type,e=>{
              events.push(e.type+'/'+e.key+'/'+e.isTrusted+'/'+edit.selectionStart);
              keys.textContent=events.join(', ');
              if(type==='keydown'){
                fetch('/blocked-host-input-key',{method:'POST',body:'fixture'}).catch(()=>{});
                if(location.pathname==='/shift') secured.focus();
              }
            });
          }
        </script>"#.to_vec())
    });
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("trusted-hover-press.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    let mut settings = json!({
            "allowLoopback":true,"browserOrigins":[site.origin],"browserExecutable":chromium,
            "browserJavaScript":true,"allowBrowserDomActions":true,"allowBrowserTrustedClick":true,
    });
    std::fs::write(&config, settings.to_string()).unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":format!("{}/steady",site.origin)}));
    assert_eq!(opened["trusted_click"], true, "{opened}");
    let id = &opened["session_id"];
    let observe = |client: &mut Client| {
        client.call("adl_observe", json!({"session_id":id,"view":"semantic"}))
    };
    let read = |client: &mut Client| client.call("adl_observe", json!({"session_id":id}));
    let control = |snapshot: &Value, label| {
        snapshot["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == label)
            .unwrap()
            .clone()
    };
    let hover = |node: &Value, revision| {
        json!({"session_id":id,
        "expected_revision":revision,"action":"hover","element_id":node["id"]})
    };
    let press = |node: &Value, revision, value| {
        json!({"session_id":id,
        "expected_revision":revision,"action":"press","element_id":node["id"],"value":value})
    };

    let before = observe(&mut client);
    let menu = control(&before, "Display menu");
    let deleted = control(&before, "Delete record");
    let editor = control(&before, "Title editor");
    let available =
        |row: &Value, action| row["actions"].as_array().unwrap().contains(&json!(action));
    assert!(
        available(&menu, "hover") && available(&editor, "press") && !available(&deleted, "hover")
    );
    assert_eq!(
        client.call("adl_act", hover(&deleted, 1))["error"]["code"],
        "E_POLICY_DENIED"
    );
    assert_eq!(
        client.call("adl_act", press(&editor, 1, "Shift+Enter"))["error"]["code"],
        "E_INVALID_ARGUMENT"
    );
    let hovered = client.call("adl_act", hover(&menu, 1));
    assert_eq!(hovered["revision"], 2, "{hovered}");
    assert!(read(&mut client).to_string().contains("Hover trusted=true"));
    assert_eq!(
        client.call("adl_act", press(&editor, 1, "ArrowLeft"))["error"]["code"],
        "E_STALE_STATE"
    );

    let latest = control(&observe(&mut client), "Title editor");
    let keyed = client.call("adl_act", press(&latest, 2, "ArrowLeft"));
    assert_eq!(keyed["revision"], 3, "{keyed}");
    let text = read(&mut client).to_string();
    assert!(
        text.contains("keydown/ArrowLeft/true/3, keyup/ArrowLeft/true/2"),
        "{text}"
    );
    assert!(!text.contains("Unexpected click"), "{text}");

    let moved = client.call(
        "adl_act",
        json!({"session_id":id,"action":"navigate",
        "expected_revision":3,"url":format!("{}/shift",site.origin)}),
    );
    assert_eq!(moved["revision"], 4, "{moved}");
    let latest = control(&observe(&mut client), "Title editor");
    let interrupted = client.call("adl_act", press(&latest, 4, "Home"));
    assert_eq!(
        interrupted["error"]["code"], "E_ACTION_UNCERTAIN",
        "{interrupted}"
    );
    let after = read(&mut client);
    assert_eq!(after["revision"], 5, "{after}");
    let text = after.to_string();
    assert!(
        text.contains("keydown/Home/true/3")
            && !text.contains("keyup/Home/")
            && !text.contains("Unexpected protected key"),
        "{text}"
    );
    assert_eq!(egress.load(Ordering::Acquire), 0);

    drop(client);
    settings["allowBrowserTrustedClick"] = json!(false);
    std::fs::write(&config, settings.to_string()).unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    let id = &opened["session_id"];
    let observed = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    let menu = control(&observed, "Display menu");
    let editor = control(&observed, "Title editor");
    assert!(available(&menu, "click") && !available(&menu, "hover"));
    assert!(available(&editor, "fill") && !available(&editor, "press"));
    assert_eq!(
        client.call(
            "adl_act",
            json!({"session_id":id,"expected_revision":1,
            "action":"hover","element_id":menu["id"]})
        )["error"]["code"],
        "E_UNSUPPORTED_ACTION",
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_scroll_back_preserve_current_revision() {
    let site = HttpFixture::start(|headers, _| {
        let first_line = headers.lines().next().unwrap_or_default();
        let text = if first_line.contains(" /two ") {
            "History page two"
        } else {
            "History page one"
        };
        ("text/html", format!("<!doctype html><title>History fixture</title><body style='height:4000px'><p>{text}</p></body>").into_bytes())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("browser-navigation.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({"allowLoopback":true, "browserOrigins":[site.origin],
            "browserExecutable":chromium, "browserJavaScript":true,"allowBrowserDomActions":true
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"url":format!("{}/one",site.origin)}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = &opened["session_id"];
    let scroll = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":1,"action":"scroll","direction":"down"}),
    );
    assert_eq!(scroll["moved"], true, "{scroll}");
    assert_eq!(scroll["revision"], 2);
    let stale = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":1,"action":"scroll","direction":"up"}),
    );
    assert_eq!(stale["error"]["code"], "E_STALE_STATE");
    let navigated = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":2,
        "action":"navigate","url":format!("{}/two",site.origin)}),
    );
    assert_eq!(navigated["revision"], 3, "{navigated}");
    assert!(
        client
            .call("adl_observe", json!({"session_id":session}))
            .to_string()
            .contains("History page two")
    );
    let returned = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":3,"action":"back"}),
    );
    assert_eq!(returned["revision"], 4, "{returned}");
    assert!(
        client
            .call("adl_observe", json!({"session_id":session}))
            .to_string()
            .contains("History page one")
    );
    let denied = client.call(
        "adl_act",
        json!({"session_id":session,"expected_revision":4,"action":"back"}),
    );
    assert_eq!(denied["ok"], false, "{denied}");
    let still_live = client.call("adl_observe", json!({"session_id":session}));
    assert_eq!(still_live["revision"], 4, "{still_live}");
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires a dedicated Xvfb display and ADL_NATIVE_TEST_CHROMIUM"]
fn visible_native_browser_opens_scoped_window_from_config() {
    let site = HttpFixture::start(|_, _| {
        (
            "text/html",
            b"<!doctype html><title>Visible fixture</title><main>Scoped window content</main>"
                .to_vec(),
        )
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("visible.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({
            "browserOrigins":[site.origin],"browserExecutable":chromium,
            "allowLoopback":true,"browserJavaScript":true,"browserHeadless":false,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();
    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(capabilities["adapters"]["browser"]["headless"], false);
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(opened["headless"], false, "{opened}");
    assert_eq!(opened["trusted_click"], false, "{opened}");
    let state = client.call("adl_observe", json!({"session_id":opened["session_id"]}));
    assert!(
        state.to_string().contains("Scoped window content"),
        "{state}"
    );
    let closed = client.call("adl_close", json!({"session_id":opened["session_id"]}));
    assert_eq!(closed["closed"], true, "{closed}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_check_select_respect_policy_and_revision() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let egress = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&egress);
    let site = HttpFixture::start(move |headers, _| {
        if headers
            .lines()
            .next()
            .is_some_and(|line| line.contains("/choice-write"))
        {
            observed.fetch_add(1, Ordering::AcqRel);
        }
        ("text/html", br#"<!doctype html><title>Native choice fixture</title>
            <label for="remember">Remember display</label><input id="remember" name="remember" type="checkbox">
            <label for="display">Display period</label><select id="display" name="period">
              <option value="day">Day view</option><option value="week">Week view</option>
              <option value="checkout">Delete item</option><option value="overlap">xgo go go</option>
              <option value="fixture@example.net">Private entry</option>
            </select><p id="receipt">Choices untouched</p>
            <script>
              const remember = document.querySelector('#remember');
              const display = document.querySelector('#display');
              const receipt = document.querySelector('#receipt');
              let changes = 0, inputs = 0;
              document.addEventListener('input', () => inputs++);
              document.addEventListener('change', () => {
                changes++;
                receipt.textContent = 'Checked '+remember.checked+' period '+display.value+
                  ' input='+inputs+' change='+changes;
                fetch('/choice-write',{method:'POST',body:'fixture'}).catch(()=>{});
              });
            </script>"#.to_vec())
    });
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("choice-policy.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({
            "allowLoopback":true, "browserExecutable":chromium, "browserOrigins":[site.origin],
            "browserJavaScript":true, "allowBrowserDomActions":true,
            "consequentialDenyLabels":["go go"],
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let sid = &opened["session_id"];
    let observe = |client: &mut Client| {
        client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}))
    };
    let control = |snapshot: &Value, name: &str| {
        snapshot["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap()
            .clone()
    };
    let first = observe(&mut client);
    let check = control(&first, "Remember display");
    let select = control(&first, "Display period");
    assert_eq!(check["checked"], false);
    assert!(
        check["actions"]
            .as_array()
            .unwrap()
            .contains(&json!("check"))
    );
    assert_eq!(
        select["options"],
        json!([{"value":"day","label":"Day view","selected":true},{"value":"week","label":"Week view"}])
    );
    assert!(!first.to_string().contains("fixture@example.net"));
    let select_at = |id: &Value, rev, value| {
        json!({"session_id":sid,"action":"select",
        "expected_revision":rev,"element_id":id,"value":value})
    };
    for forbidden in ["checkout", "overlap", "fixture@example.net"] {
        let result = client.call("adl_act", select_at(&select["id"], 1, forbidden));
        assert_eq!(result["error"]["code"], "E_POLICY_DENIED", "{result}");
    }
    let applied = client.call(
        "adl_act",
        json!({"session_id":sid,"action":"check","expected_revision":1,
        "element_id":check["id"],"checked":true}),
    );
    assert_eq!(applied["revision"], 2, "{applied}");
    let stale = client.call("adl_act", select_at(&select["id"], 1, "week"));
    assert_eq!(stale["error"]["code"], "E_STALE_STATE");
    let second = observe(&mut client);
    assert_eq!(control(&second, "Remember display")["checked"], true);
    let select = control(&second, "Display period");
    let selected = client.call("adl_act", select_at(&select["id"], 2, "Week view"));
    assert_eq!(selected["revision"], 3, "{selected}");
    let text = client
        .call("adl_observe", json!({"session_id":sid}))
        .to_string();
    assert!(
        text.contains("Checked true period week input=2 change=2"),
        "{text}"
    );
    assert_eq!(egress.load(Ordering::Acquire), 0);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_select_options_search_page_mask_and_select_beyond_the_inline_page() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let swap = Arc::new(AtomicBool::new(false));
    let switch = Arc::clone(&swap);
    let many: String = (0..150)
        .map(|index| {
            format!(
                "<option value=\"v{index}\"{}{}>候補{index}</option>",
                if index == 0 { " disabled" } else { "" },
                if index == 149 { " selected" } else { "" },
            )
        })
        .collect();
    let page = format!(
        r#"<!doctype html><title>Native options fixture</title>
<label for="many">項目</label><select id="many" name="many">{many}</select>
<label for="color">色</label><select id="color" name="color">
  <option>Password=PRIVATE_CANARY</option><option>Blue</option>
  <option data-adl-sensitive value="hidden-value">Hidden choice</option></select>
<div data-adl-sensitive><label for="locked">Locked</label>
  <select id="locked"><option>PROTECTED_CANARY</option></select></div>
<p id="receipt">Untouched</p>
<script>
  document.addEventListener('change', event => {{
    document.querySelector('#receipt').textContent = 'change/' + event.target.id + '/' + event.target.value;
  }});
  const timer = setInterval(() => fetch('/switch').then(r => r.text()).then(text => {{
    if (text !== 'on') return;
    clearInterval(timer);
    const option = document.querySelector('#many').options[130];
    option.replaceWith(option.cloneNode(true));
    document.querySelector('#receipt').textContent = 'Option was replaced';
  }}), 200);
</script>"#
    );
    let site = HttpFixture::start(move |headers, _| {
        if headers
            .lines()
            .next()
            .is_some_and(|line| line.contains("/switch"))
        {
            let answer: &[u8] = if switch.load(Ordering::Acquire) { b"on" } else { b"off" };
            return ("text/plain", answer.to_vec());
        }
        ("text/html; charset=utf-8", page.clone().into_bytes())
    });
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("options-policy.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({
            "allowLoopback":true, "browserExecutable":chromium, "browserOrigins":[site.origin],
            "browserJavaScript":true, "allowBrowserDomActions":true,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let sid = &opened["session_id"];
    let row = |snapshot: &Value, name: &str| {
        snapshot["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("{name} in {snapshot}"))
            .clone()
    };
    let first = client.call(
        "adl_observe",
        json!({"session_id":sid,"view":"semantic","byte_budget":32000}),
    );
    let many = row(&first, "項目");
    assert_eq!(many["options_total"], 150, "{many}");
    assert_eq!(many["options_truncated"], true);
    assert_eq!(many["options_truncation"], json!(["source_limit"]));
    assert_eq!(many["value"], "v149");
    assert_eq!(many["options"].as_array().unwrap().len(), 100);
    assert!(many["actions"].as_array().unwrap().contains(&json!("select")));
    assert!(!first.to_string().contains("PROTECTED_CANARY"));
    assert!(!first.to_string().contains("PRIVATE_CANARY"));
    assert!(!first.to_string().contains("hidden-value"));
    let id = many["id"].clone();
    let options = |client: &mut Client, budget: u64, request: Value| {
        client.call(
            "adl_observe",
            json!({"session_id":sid,"byte_budget":budget,"options":request}),
        )
    };

    // A row that cannot fit the page keeps its identity, total and value and says why.
    let tiny = client.call(
        "adl_observe",
        json!({"session_id":sid,"byte_budget":1024,"scope":format!("id:{}", id.as_str().unwrap())}),
    );
    let tiny_row = &tiny["elements"][0];
    assert_eq!(tiny_row["options_total"], 150, "{tiny}");
    assert_eq!(tiny_row["value"], "v149");
    assert!(tiny_row.get("options").is_none(), "{tiny}");
    assert_eq!(tiny_row["options_truncated"], true);
    assert!(
        tiny_row["options_truncation"]
            .as_array()
            .unwrap()
            .contains(&json!("response_budget"))
    );

    let found = options(&mut client, 1024, json!({"element_id":id,"query":"候補149"}));
    assert_eq!(found["options"]["matched"], 1, "{found}");
    assert_eq!(found["options"]["items"][0]["selected"], true);
    assert_eq!(found["options"]["items"][0]["value"], "v149");
    assert_eq!(found["options"]["element_id"], id);
    assert!(found.to_string().len() <= 1024);
    let by_value = options(&mut client, 32000, json!({"element_id":id,"query":"V14"}));
    assert_eq!(by_value["options"]["matched"], 11, "{by_value}");
    let default_page = options(&mut client, 32000, json!({"element_id":id}));
    assert_eq!(default_page["options"]["items"].as_array().unwrap().len(), 50);
    assert_eq!(default_page["options"]["next_offset"], 50);
    assert_eq!(default_page["truncated"], true);
    let page = options(&mut client, 32000, json!({"element_id":id,"limit":100}));
    assert_eq!(page["options"]["total"], 150);
    assert_eq!(page["options"]["next_offset"], 100);
    assert_eq!(page["options"]["items"][0]["disabled"], true);
    assert_eq!(page["options"]["items"][0]["selected"], false);
    let last = options(&mut client, 32000, json!({"element_id":id,"offset":100,"limit":100}));
    assert_eq!(last["options"]["items"].as_array().unwrap().len(), 50);
    assert!(last["options"]["next_offset"].is_null());
    assert_eq!(last["truncated"], false);
    assert_eq!(last["revision"], first["revision"]);
    let beyond = options(&mut client, 32000, json!({"element_id":id,"offset":150}));
    assert_eq!(beyond["options"]["items"], json!([]), "{beyond}");
    assert_eq!(beyond["options"]["matched"], 150);

    // Bad arguments and unavailable targets use the legacy error codes.
    for bad in [
        json!({"element_id":id,"limit":101}),
        json!({"element_id":id,"limit":0}),
        json!({"element_id":id,"offset":-1}),
        json!({"element_id":id,"query":"あ".repeat(513)}),
        json!({"element_id":id,"extra":true}),
        json!({"element_id":""}),
    ] {
        let result = options(&mut client, 32000, bad.clone());
        assert_eq!(result["error"]["code"], "E_INVALID_ARGUMENT", "{bad}: {result}");
    }
    for (conflict, value) in [
        ("scope", json!("role:combobox")),
        ("depth", json!(2)),
        ("since_revision", json!(1)),
        ("include", json!(["name"])),
        ("format", json!("compact")),
        ("representation", json!("full")),
        ("cursor", json!("c_x")),
        ("text", json!({"element_id":id})),
    ] {
        let mut arguments = json!({"session_id":sid,"options":{"element_id":id}});
        arguments[conflict] = value;
        let result = client.call("adl_observe", arguments);
        assert_eq!(result["error"]["code"], "E_INVALID_ARGUMENT", "{conflict}: {result}");
    }
    let missing = options(&mut client, 32000, json!({"element_id":"sem-nope"}));
    assert_eq!(missing["error"]["code"], "E_TARGET_NOT_FOUND", "{missing}");

    // Masked choices: a query only sees what the reader may see.
    let color = row(&first, "色");
    let hidden = options(&mut client, 32000, json!({"element_id":color["id"],"query":"PRIVATE_CANARY"}));
    assert_eq!(hidden["options"]["matched"], 0, "{hidden}");
    let by_secret_value = options(&mut client, 32000, json!({"element_id":color["id"],"query":"hidden-value"}));
    assert_eq!(by_secret_value["options"]["matched"], 0, "{by_secret_value}");
    let listed = options(&mut client, 32000, json!({"element_id":color["id"]}));
    let text = listed.to_string();
    assert!(!text.contains("PRIVATE_CANARY") && !text.contains("hidden-value"), "{text}");
    let labels: Vec<_> = listed["options"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(labels, ["[redacted]", "Blue", "[redacted]"]);
    assert!(
        first["elements"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["name"] != "Locked")
    );

    // A choice beyond the inline page is selected by label, validated against the live DOM.
    let applied = client.call(
        "adl_act",
        json!({"session_id":sid,"action":"select","expected_revision":first["revision"],
            "element_id":id,"value":"候補120"}),
    );
    assert_eq!(applied["status"], "applied", "{applied}");
    let stale = options(&mut client, 32000, json!({"element_id":id}));
    assert_eq!(stale["error"]["code"], "E_STALE_STATE", "{stale}");
    let second = client.call("adl_observe", json!({"session_id":sid,"view":"semantic","byte_budget":32000}));
    let many = row(&second, "項目");
    assert_eq!(many["value"], "v120");
    let found = options(&mut client, 32000, json!({"element_id":many["id"],"query":"候補120"}));
    assert_eq!(found["options"]["items"][0]["selected"], true, "{found}");
    assert!(
        client
            .call("adl_observe", json!({"session_id":sid}))
            .to_string()
            .contains("change/many/v120")
    );

    // An option replaced between the observation and the selection fails closed.
    // (A fresh session: the first action closes the renderer's resource network for good.)
    drop(client);
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let sid = &opened["session_id"];
    let third = client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}));
    let many = row(&third, "項目");
    swap.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(1500));
    let swapped_in = client.call(
        "adl_act",
        json!({"session_id":sid,"action":"select","expected_revision":third["revision"],
            "element_id":many["id"],"value":"候補130"}),
    );
    assert_eq!(swapped_in["error"]["code"], "E_STALE_STATE", "{swapped_in}");
    let receipt = client.call("adl_observe", json!({"session_id":sid})).to_string();
    assert!(
        receipt.contains("Option was replaced") && !receipt.contains("change/many/v130"),
        "{receipt}"
    );
    drop(client);

    // Read-only sessions still search and page the choices, and say so.
    let read_only = dir.path().join("options-read-only.json");
    std::fs::write(
        &read_only,
        json!({"allowLoopback":true, "browserExecutable":chromium, "browserOrigins":[site.origin]}).to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), read_only.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let sid = &opened["session_id"];
    let view = client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}));
    let many = row(&view, "項目");
    assert_eq!(many["options_total"], 150, "{many}");
    assert!(many.get("options").is_none());
    let page = client.call(
        "adl_observe",
        json!({"session_id":sid,"options":{"element_id":many["id"],"query":"候補14","limit":100}}),
    );
    assert_eq!(page["read_only"], true, "{page}");
    assert_eq!(page["options"]["matched"], 11);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_viewport_capture_and_record_follow_origin_grants() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let fixture = || {
        HttpFixture::start(|_, _| {
            (
                "text/html",
                br#"<!doctype html><title>Native visual fixture</title>
                <body style="background:#fff">
                <p>Public specimen</p><p data-adl-sensitive>private specimen</p>
                </body>"#
                    .to_vec(),
            )
        })
    };
    let enabled = fixture();
    let disabled = fixture();
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("browser-visual.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({"allowLoopback":true,"browserExecutable":chromium,
            "browserOrigins":[enabled.origin,disabled.origin],
            "browserVisualOrigins":[enabled.origin]})
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"url":enabled.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = &opened["session_id"];
    let response = |client: &mut Client, name: &str, args: Value| {
        let wire = client.rpc("tools/call", json!({"name":name,"arguments":args}));
        let result = &wire["result"];
        let metadata: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        (metadata, result["content"].as_array().unwrap().clone())
    };
    let assert_png = |block: &Value| {
        assert_eq!(block["mimeType"], "image/png");
        assert!(
            STANDARD
                .decode(block["data"].as_str().unwrap())
                .unwrap()
                .starts_with(b"\x89PNG\r\n\x1a\n")
        );
    };
    let (frame, blocks) = response(
        &mut client,
        "adl_capture",
        json!({"session_id":session,"max_dimension":128}),
    );
    assert_eq!(frame["ok"], true, "{frame}");
    assert_eq!(frame["coordinate_space"], "viewport_css_pixels");
    assert_eq!(frame["redacted"], true);
    assert_eq!(blocks.len(), 2);
    assert_png(&blocks[1]);
    let (sequence, blocks) = response(
        &mut client,
        "adl_record",
        json!({"session_id":session,"frame_count":2,"interval_ms":50,"max_dimension":128}),
    );
    assert_eq!(sequence["ok"], true, "{sequence}");
    assert_eq!(sequence["session_id"], *session);
    assert_eq!(sequence["frames"].as_array().unwrap().len(), 2);
    assert_eq!(blocks.len(), 3);
    for frame in &blocks[1..] {
        assert_png(frame);
    }
    let other = client.call("adl_open", json!({"url":disabled.origin}));
    assert_eq!(other["ok"], true, "{other}");
    let (denied, blocks) = response(
        &mut client,
        "adl_capture",
        json!({"session_id":other["session_id"]}),
    );
    assert_eq!(denied["error"]["code"], "E_PRIVACY_BLOCKED");
    assert_eq!(blocks.len(), 1);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn compatibility_capture_is_scoped_to_the_named_target_and_audited() {
    let site = HttpFixture::start(|_, _| {
        ("text/html", br#"<!doctype html><title>Visual policy fixture</title>
            <p>Visible sample</p><p data-private>Local masked sample</p>"#.to_vec())
    });
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("legacy.json");
    let audit = directory.path().join("audit.jsonl");
    std::fs::write(&policy, json!({
        "allowLoopback":true, "allowedOrigins":[site.origin], "auditPath":"audit.jsonl",
        "browserTargets":[
            {"id":"yes","label":"Capture", "url":format!("{}/capture",site.origin), "classification":"PUBLIC",
              "visual":{"enabled":true,"maskSelectors":["[data-private]"]}},
            {"id":"no","label":"Read", "url":format!("{}/read",site.origin), "classification":"PUBLIC"}
        ]
    }).to_string()).unwrap();
    let browser = std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap();
    let mut client = Client::launch_wait_with_browser(
        &[OsStr::new("--config"), policy.as_os_str()], directory.path(), None, Some(&browser),
    );
    client.initialize();
    let targets = client.call("adl_targets", json!({"surface":"browser"}));
    let rows = targets["targets"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["application_id"] == "yes" && row["visual_capture"] == true));
    assert!(rows.iter().any(|row| row["application_id"] == "no" && row["visual_capture"] == false));
    let capture = |client: &mut Client, alias| {
        let opened = client.call("adl_open", json!({"target_id":alias}));
        assert_eq!(opened["ok"], true, "{opened}");
        let wire = client.rpc("tools/call", json!({"name":"adl_capture","arguments":{
            "session_id":opened["session_id"],"max_dimension":128
        }}));
        let blocks = wire["result"]["content"].as_array().unwrap();
        let metadata: Value = serde_json::from_str(blocks[0]["text"].as_str().unwrap()).unwrap();
        (opened["session_id"].clone(), metadata, blocks.clone())
    };
    let (id, frame, blocks) = capture(&mut client, "yes");
    assert_eq!(frame["redacted"], true, "{frame}");
    assert_eq!(blocks[1]["mimeType"], "image/png");
    let (_, denied, blocks) = capture(&mut client, "no");
    assert_eq!(denied["error"]["code"], "E_PRIVACY_BLOCKED");
    assert_eq!(blocks.len(), 1);
    let text = std::fs::read_to_string(audit).unwrap();
    let captures: Vec<_> = text.lines().map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|row| row["event"] == "capture").collect();
    assert_eq!(captures.len(), 1);
    assert_eq!(captures[0]["session_id"], id);
}

/// A capture the privacy planner cannot mask safely (a private control inside a painted effect, as on
/// the real docs.python.org header) is refused, and the refusal leaves the session fully usable even
/// while the page has many blocked subresources.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn refused_capture_leaves_the_browser_session_usable_for_links() {
    let site = HttpFixture::start(|headers, _| {
        let path = headers.lines().next().unwrap().split_whitespace().nth(1).unwrap().to_owned();
        if path == "/next" {
            return ("text/html", b"<!doctype html><title>Second</title><h1>Second page reached</h1>".to_vec());
        }
        let images: String = (0..150).map(|i| format!("<img src='/i/{i}.png' width=1 height=1>")).collect();
        ("text/html", format!(
            "<!doctype html><title>Effect fixture</title>             <div style='box-shadow:0 0 4px #000;padding:4px'><input type=search name=q aria-label='Quick search'></div>             <p><a href='/next'>Next page</a></p>{images}"
        ).into_bytes())
    });
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy.json");
    std::fs::write(&policy, json!({
        "allowLoopback":true, "allowedOrigins":[site.origin],
        "browserTargets":[{"id":"effects","label":"Effects","url":format!("{}/",site.origin),
            "classification":"PUBLIC","visual":{"enabled":true},
            "controls":[{"selector":"a[href=\"/next\"]","actions":["click"]}]}]
    }).to_string()).unwrap();
    let browser = std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap();
    let mut client = Client::launch_wait_with_browser(
        &[OsStr::new("--config"), policy.as_os_str()], directory.path(), None, Some(&browser),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"target_id":"effects"}));
    assert_eq!(opened["ok"], true, "{opened}");
    let id = opened["session_id"].clone();
    for _ in 0..2 {
        let denied = client.call("adl_capture", json!({"session_id":id,"max_dimension":128}));
        assert_eq!(denied["error"]["code"], "E_PRIVACY_BLOCKED", "{denied}");
    }
    let page = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    assert_eq!(page["ok"], true, "{page}");
    let link = page["elements"].as_array().unwrap().iter()
        .find(|element| element["name"] == "Next page").expect("link observable after a refused capture");
    let moved = client.call("adl_act", json!({
        "session_id":id,"expected_revision":page["revision"],"action":"follow_link","element_id":link["id"],
    }));
    assert_eq!(moved["ok"], true, "follow_link after a refused capture: {moved}");
    let document = client.call("adl_observe", json!({"session_id":id}));
    assert!(document.to_string().contains("Second page reached"), "{document}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_locators_resolve_unique_visible_public_roles() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let replace = Arc::new(AtomicBool::new(false));
    let state = Arc::clone(&replace);
    let site = HttpFixture::start(move |headers, _| {
        let path = headers
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        match path {
            "/state" => (
                "text/plain",
                vec![if state.load(Ordering::Acquire) { b'1' } else { b'0' }],
            ),
            "/many" => (
                "text/html",
                "<button>Many rows</button>".repeat(140).into_bytes(),
            ),
            _ => ("text/html", br#"<!doctype html><title>Semantic locators</title>
                <label for="memo">Memo caption</label><input id="memo" aria-label="Memo entry" placeholder="Write memo" data-testid="memo-control-12">
                <input hidden aria-label="Hidden copy" placeholder="Write memo" data-testid="memo-control-12">
                <input aria-label="First search" placeholder="Repeat here">
                <input aria-label="Second search" placeholder="Repeat here">
                <button type="button" data-testid="fixture@example.test">Contact information</button>
                <span id="caption">Update status</span>
                <button id="update" type="button" aria-labelledby="caption">Update</button>
                <button type="button">Duplicate item</button>
                <button type="button" disabled>Duplicate item</button>
                <button type="button" aria-label="Contact fixture@example.test">Contact</button>
                <span id="private-caption" data-adl-sensitive>Masked ARIA source</span>
                <button type="button" aria-labelledby="private-caption">Mask fallback</button>
                <button id="ready" hidden>Reference replaced</button>
                <p id="status">Waiting for action</p>
                <script>
                    const update = document.querySelector('#update');
                    update.addEventListener('click', () => {
                        document.querySelector('#status').textContent = 'Resolved control acted once';
                    });
                    const timer = setInterval(async () => {
                        if (await (await fetch('/state')).text() !== '1') return;
                        clearInterval(timer);
                        const caption = document.querySelector('#caption');
                        caption.replaceWith(caption.cloneNode(true));
                        document.querySelector('#ready').hidden = false;
                    }, 100);
                </script>"#.to_vec()),
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("locators.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({
            "allowLoopback":true,"browserOrigins":[site.origin],"browserExecutable":chromium,
            "browserJavaScript":true,"allowBrowserDomActions":true,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(
        &[OsStr::new("--config"), config.as_os_str()],
        directory.path(),
    );
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = &opened["session_id"];
    let lookup = |value| json!({"session_id":session,"view":"semantic","locator":value});
    let button = |name| json!({"by":"role","role":"button","name":name});

    let malformed = client.call(
        "adl_observe",
        lookup(json!({"by":"css","selector":"#update"})),
    );
    assert_eq!(
        malformed["error"]["code"], "E_INVALID_ARGUMENT",
        "{malformed}"
    );
    let duplicated = client.call("adl_observe", lookup(button("Duplicate item")));
    assert_eq!(
        duplicated["error"]["code"], "E_AMBIGUOUS_TARGET",
        "{duplicated}"
    );
    for name in [
        "Contact fixture@example.test",
        "Masked ARIA source",
        "Update",
    ] {
        let withheld = client.call("adl_observe", lookup(button(name)));
        assert_eq!(
            withheld["error"]["code"], "E_TARGET_NOT_FOUND",
            "{withheld}"
        );
    }
    let redacted = client.call("adl_observe", lookup(button("Contact [redacted]")));
    assert_eq!(
        redacted["elements"][0]["name"], "Contact [redacted]",
        "{redacted}"
    );
    assert!(!redacted.to_string().contains("fixture@example.test"));

    let alias = client.call(
        "adl_observe",
        lookup(json!({"by":"label","label":"Memo  caption"})),
    );
    assert_eq!(alias["elements"][0]["locator_role"], "textbox", "{alias}");
    assert_eq!(alias["elements"][0]["name"], "Memo entry", "{alias}");
    assert_eq!(alias["elements"][0]["actions"], json!(["fill"]));
    for selector in [
        json!({"by":"placeholder","placeholder":"Write  memo"}),
        json!({"by":"test_id","test_id":"memo-control-12"}),
    ] {
        let located = client.call("adl_observe", lookup(selector));
        assert_eq!(located["elements"][0]["name"], "Memo entry", "{located}");
        assert!(
            !located.to_string().contains("memo-control-12"),
            "{located}"
        );
    }
    for selector in [
        json!({"by":"test_id","test_id":"Memo-control-12"}),
        json!({"by":"test_id","test_id":"fixture@example.test"}),
    ] {
        let withheld = client.call("adl_observe", lookup(selector));
        assert_eq!(
            withheld["error"]["code"], "E_TARGET_NOT_FOUND",
            "{withheld}"
        );
    }
    let ambiguous = client.call(
        "adl_observe",
        lookup(json!({"by":"placeholder","placeholder":"Repeat here"})),
    );
    assert_eq!(
        ambiguous["error"]["code"], "E_AMBIGUOUS_TARGET",
        "{ambiguous}"
    );

    let click_target = client.call("adl_observe", lookup(button("Update status")));
    assert_eq!(click_target["elements"].as_array().unwrap().len(), 1);
    assert_eq!(
        click_target["elements"][0]["locator_role"], "button",
        "{click_target}"
    );
    let unselected_fill = client.call("adl_act", json!({
        "session_id":session,"expected_revision":1,"action":"fill","element_id":alias["elements"][0]["id"],"value":"no",
    }));
    assert_eq!(
        unselected_fill["error"]["code"], "E_STALE_STATE",
        "{unselected_fill}"
    );
    replace.store(true, Ordering::Release);
    let waited = client.call("adl_wait", json!({
        "session_id":session,"timeout_ms":6000,"condition":{"role":"button","name":"Reference replaced"},
    }));
    assert_eq!(waited["matched"], true, "{waited}");
    let click = |id: &Value| json!({"session_id":session,"expected_revision":1,"action":"click","element_id":id});
    let stale = client.call("adl_act", click(&click_target["elements"][0]["id"]));
    assert_eq!(stale["error"]["code"], "E_STALE_STATE", "{stale}");
    let live = client.call("adl_observe", lookup(button("Update status")));
    let applied = client.call("adl_act", click(&live["elements"][0]["id"]));
    assert_eq!(applied["revision"], 2, "{applied}");
    let text = client.call("adl_observe", json!({"session_id":session}));
    assert!(
        text.to_string().contains("Resolved control acted once"),
        "{text}"
    );

    let many = client.call("adl_act", json!({
        "session_id":session,"expected_revision":2,"action":"navigate","url":format!("{}/many",site.origin),
    }));
    assert_eq!(many["revision"], 3, "{many}");
    let truncated = client.call("adl_observe", lookup(button("Many rows")));
    assert_eq!(
        truncated["error"]["code"], "E_RESOURCE_LIMIT",
        "{truncated}"
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_wait_observes_live_redacted_conditions_without_publishing_actions() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let ready = Arc::new(AtomicUsize::new(0));
    let state = ready.clone();
    let reads = Arc::new(AtomicUsize::new(0));
    let visits = reads.clone();
    let site = HttpFixture::start(move |headers, _| {
        let path = headers
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        match path {
            "/state" => {
                visits.fetch_add(1, Ordering::AcqRel);
                (
                    "text/plain",
                    state.load(Ordering::Acquire).to_string().into_bytes(),
                )
            }
            "/many" => (
                "text/html",
                "<button>Listed control</button>".repeat(140).into_bytes(),
            ),
            "/next" => ("text/html", b"<p>Destination</p>".to_vec()),
            _ => (
                "text/html",
                br#"
                <button id="ready" disabled>Pending Ready</button>
                <button id="disappear">Transient</button>
                <button id="reveal" hidden>Now shown</button>
                <button>fixture@example.test</button>
                <a href="/next">Previously observed link</a>
                <script>
                    setInterval(() => fetch('/state').then(r => r.text()).then(value => {
                        if (value === '0') return;
                        document.getElementById('ready').disabled = false;
                        if (value === '2') document.getElementById('disappear')?.remove();
                        document.getElementById('reveal').hidden = false;
                    }), 75);
                </script>"#
                    .to_vec(),
            ),
        }
    });
    let executable =
        std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("native.json");
    std::fs::write(
        &config,
        json!({
            "allowLoopback":true,"browserOrigins":[site.origin],
            "browserJavaScript":true,"browserExecutable":executable,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let id = opened["session_id"].as_str().unwrap();
    let observed = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    let elements = observed["elements"].as_array().unwrap();
    let observed_id = |name: &str| {
        elements
            .iter()
            .find(|element| element["name"] == name)
            .unwrap()["id"]
            .clone()
    };
    let transient = observed_id("Transient");
    let previous = observed_id("Previously observed link");
    let wait = |condition, timeout_ms| json!({"session_id":id,"condition":condition,"timeout_ms":timeout_ms});
    let matched = json!({"ok":true,"revision":1,"matched":true});
    assert_eq!(
        client.call(
            "adl_wait",
            wait(json!({"role":"button","name":"Pending Ready"}), 3000)
        ),
        matched
    );
    for condition in [
        json!({"name":"Pending Ready","state":"enabled"}),
        json!({"name":"pending ready"}),
        json!({"name":"fixture@example.test"}),
        json!({"element_id":transient,"state":"hidden"}),
    ] {
        let started = Instant::now();
        let result = client.call("adl_wait", wait(condition, 110));
        assert_eq!(result["error"]["code"], "E_TIMEOUT", "{result}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
    assert_eq!(
        client.call(
            "adl_wait",
            wait(
                json!({"element_id":"different-session-ref","state":"hidden"}),
                100
            )
        )["error"]["code"],
        "E_STALE_STATE"
    );
    assert_eq!(
        client.call("adl_wait", wait(json!({"state":"hidden"}), 100))["error"]["code"],
        "E_INVALID_ARGUMENT"
    );
    assert_eq!(
        client.call("adl_wait", wait(json!({"role":"button"}), 9))["error"]["code"],
        "E_INVALID_ARGUMENT"
    );

    let reveal = ready.clone();
    let update = thread::spawn(move || {
        thread::sleep(Duration::from_millis(125));
        reveal.store(1, Ordering::Release);
    });
    assert_eq!(
        client.call(
            "adl_wait",
            wait(json!({"name":"Now shown","state":"visible"}), 4000)
        ),
        matched
    );
    update.join().unwrap();
    assert_eq!(
        client.call(
            "adl_wait",
            wait(json!({"name":"Pending Ready","state":"enabled"}), 3000)
        ),
        matched
    );
    let hide = thread::spawn(move || {
        thread::sleep(Duration::from_millis(125));
        ready.store(2, Ordering::Release);
    });
    assert_eq!(
        client.call(
            "adl_wait",
            wait(json!({"element_id":transient,"state":"hidden"}), 3000)
        ),
        matched
    );
    hide.join().unwrap();

    // Cancellation notifications suppress the RPC reply. A stalled waiter would
    // continue servicing the fixture's renderer GETs after that notification.
    let prior = reads.load(Ordering::Acquire);
    client.next += 1;
    let request_id = client.next;
    writeln!(
        client.input.as_mut().unwrap(),
        "{}",
        json!({
            "jsonrpc":"2.0","id":request_id,"method":"tools/call",
            "params":{"name":"adl_wait","arguments":wait(json!({"name":"Never appears"}), 4000)}
        })
    )
    .unwrap();
    let await_dispatch = Instant::now() + Duration::from_secs(2);
    while reads.load(Ordering::Acquire) == prior {
        assert!(
            Instant::now() < await_dispatch,
            "wait did not service the fixture"
        );
        thread::sleep(Duration::from_millis(10));
    }
    writeln!(
        client.input.as_mut().unwrap(),
        "{}",
        json!({
            "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":request_id}
        })
    )
    .unwrap();
    thread::sleep(Duration::from_millis(165));
    let cancelled_at = reads.load(Ordering::Acquire);
    thread::sleep(Duration::from_millis(180));
    assert_eq!(reads.load(Ordering::Acquire), cancelled_at);

    let moved = client.call(
        "adl_act",
        json!({"session_id":id,"expected_revision":1,
        "action":"follow_link","element_id":previous}),
    );
    assert_eq!(moved["revision"], 2, "{moved}");
    let many = format!("{}/many", site.origin);
    let moved = client.call(
        "adl_act",
        json!({"session_id":id,"expected_revision":2,"action":"navigate","url":many}),
    );
    assert_eq!(moved["revision"], 3, "{moved}");
    let missing = client.call(
        "adl_wait",
        wait(json!({"name":"Unknown","state":"hidden"}), 180),
    );
    assert_eq!(missing["error"]["code"], "E_TIMEOUT", "{missing}");
    let read = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    assert_eq!(read["truncated"], true);
    assert_eq!(read["revision"], 3);
}

// Replaces the Linux-only sh-script helper: the fake desktop helper is a Rust
// binary, so this test now runs on Windows and Linux alike.
#[test]
fn desktop_wait_rejects_an_id_invalidated_by_the_snapshot_it_polls() {
    let dir = tempfile::tempdir().unwrap();
    let fake = fake_desktop::Fake::new(dir.path()).script(json!({
        "auto_revision": true,
        "label": "Waiting fixture",
        "mutations_enabled": false,
        "window": {"bounds":{"x":0.0,"y":0.0,"width":80.0,"height":30.0}, "display_ids":[]},
        "elements": [{"id":"fixture-element","role":"button","name":"Ready button","enabled":true}],
    }));
    let config = fake.config(json!({"operationMode":"read_only"}));
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let targets = client.call("adl_targets", json!({"surface":"desktop"}));
    assert_eq!(targets["targets"][0]["target_id"], "t_fixture", "{targets}");
    for state in ["visible", "hidden", "enabled", "name-enabled"] {
        let opened = client.call(
            "adl_open",
            json!({"target_id":"t_fixture","mode":"background_semantic"}),
        );
        let session = opened["session_id"].as_str().unwrap();
        let seen = client.call("adl_observe", json!({"session_id":session}));
        assert_eq!(seen["revision"], 1);
        let element = &seen["elements"][0]["id"];
        assert_eq!(element, "fixture-element");
        let condition = match state {
            "name-enabled" => json!({"name":"Ready button","state":"enabled"}),
            "hidden" => json!({"element_id":element,"name":"Absent label","state":state}),
            _ => json!({"element_id":element,"state":state}),
        };
        let result = client.call(
            "adl_wait",
            json!({"session_id":session,"condition":condition,"timeout_ms":2000}),
        );
        if state == "name-enabled" {
            assert_eq!(result, json!({"ok":true,"revision":2,"matched":true}));
        } else {
            assert_eq!(result["error"]["code"], "E_STALE_STATE", "{result}");
        }
        assert_eq!(
            client.call("adl_close", json!({"session_id":session}))["closed"],
            true
        );
    }

    let opened = client.call(
        "adl_open",
        json!({"target_id":"t_fixture","mode":"background_semantic"}),
    );
    let id = opened["session_id"].as_str().unwrap();
    assert_eq!(
        client.call("adl_observe", json!({"session_id":id}))["revision"],
        1
    );
    let submit = |client: &mut Client, label, revision| {
        client.call(
            "adl_execute",
            json!({
                "steps":[{"session_id":id,"action":"wait_for","name":label,"timeout_ms":5000},
                         {"session_id":id,"action":"read_state"}],
                "expected_revisions":{(id):revision},
            }),
        )
    };
    let task = submit(&mut client, "Ready button", 1);
    let completed = await_task(&mut client, &task["task_id"], &["completed", "failed"]);
    assert_eq!(completed["status"], "completed", "{completed}");
    assert_eq!(completed["results"][0]["revision"], 2);
    assert_eq!(completed["results"][1]["revision"], 3);
    let task = submit(&mut client, "Never appears", 3);
    let running = await_task(&mut client, &task["task_id"], &["running", "failed"]);
    assert_eq!(running["status"], "running", "{running}");
    assert_eq!(
        client.call(
            "adl_task",
            json!({"task_id":task["task_id"],"command":"cancel"})
        )["ok"],
        true
    );
    let cancelled = await_task(&mut client, &task["task_id"], &["cancelled", "failed"]);
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["results"][1]["status"], "not_executed");
    assert_eq!(
        client.call("adl_close", json!({"session_id":id}))["closed"],
        true
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_batch_runs_in_order_and_cancels_without_replaying_steps() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    let ready = Arc::new(AtomicBool::new(false));
    let state = Arc::clone(&ready);
    let visits = Arc::new(AtomicUsize::new(0));
    let visited = Arc::clone(&visits);
    let site = HttpFixture::start(move |headers, _| {
        let path = headers
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        match path {
            "/state" => (
                "text/plain",
                vec![if state.load(Ordering::Acquire) {
                    b'1'
                } else {
                    b'0'
                }],
            ),
            "/destination" | "/trap" => {
                visited.fetch_add(1, Ordering::AcqRel);
                ("text/html", b"<main>Batch destination</main>".to_vec())
            }
            _ => (
                "text/html",
                br#"
                <button id="ready" hidden>Batch ready</button>
                <script>
                    setInterval(() => fetch('/state').then(r => r.text()).then(state => {
                        if (state === '1') document.getElementById('ready').hidden = false;
                    }), 75);
                </script>"#
                    .to_vec(),
            ),
        }
    });
    let executable =
        std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("native.json");
    std::fs::write(
        &config,
        json!({"allowLoopback":true,"browserOrigins":[site.origin],
        "browserJavaScript":true,"browserExecutable":executable})
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let id = opened["session_id"].as_str().unwrap();
    let navigate = |path: &str| json!({"session_id":id,"action":"navigate","url":format!("{}{path}",site.origin)});
    let read = || json!({"session_id":id,"action":"read_state"});
    let execute =
        |steps: Vec<Value>, revision| json!({"steps":steps,"expected_revisions":{(id):revision}});

    let malformed = client.call(
        "adl_execute",
        execute(
            vec![
                navigate("/trap"),
                json!({"session_id":id,"action":"read_state","unexpected":true}),
            ],
            1,
        ),
    );
    assert_eq!(malformed["error"]["code"], "E_INVALID_ARGUMENT");
    let ahead = client.call("adl_execute", execute(vec![navigate("/trap")], 7));
    assert_eq!(ahead["error"]["code"], "E_STALE_STATE");
    assert_eq!(visits.load(Ordering::Acquire), 0);

    let submitted = client.call("adl_execute", execute(vec![
        json!({"session_id":id,"action":"wait_for","role":"button","name":"Batch ready","timeout_ms":6000}),
        navigate("/destination"), read()
    ], 1));
    assert_eq!(submitted["ok"], true, "{submitted}");
    let running = await_task(&mut client, &submitted["task_id"], &["running", "failed"]);
    assert_eq!(running["status"], "running", "{running}");
    assert_eq!(visits.load(Ordering::Acquire), 0);
    ready.store(true, Ordering::Release);
    let completed = await_task(&mut client, &submitted["task_id"], &["completed", "failed"]);
    assert_eq!(completed["status"], "completed", "{completed}");
    let revisions: Vec<_> = completed["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["revision"].as_u64().unwrap())
        .collect();
    assert_eq!(revisions, [1, 2, 2]);
    assert_eq!(visits.load(Ordering::Acquire), 1);

    let mut old = read();
    old["expected_revision"] = json!(1);
    let stale = client.call("adl_execute", execute(vec![old], 2));
    let stale = await_task(&mut client, &stale["task_id"], &["failed", "completed"]);
    assert_eq!(stale["status"], "failed", "{stale}");
    assert_eq!(stale["results"][0]["error"]["code"], "E_STALE_STATE");

    let pending = client.call("adl_execute", execute(vec![
        json!({"session_id":id,"action":"wait_for","name":"Never appears","timeout_ms":6000}),
        navigate("/trap")
    ], 2));
    let running = await_task(&mut client, &pending["task_id"], &["running", "failed"]);
    assert_eq!(running["status"], "running", "{running}");
    let cancel = client.call(
        "adl_task",
        json!({"task_id":pending["task_id"],"command":"cancel"}),
    );
    assert_eq!(cancel["ok"], true, "{cancel}");
    let cancelled = await_task(&mut client, &pending["task_id"], &["cancelled", "failed"]);
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["results"][1]["status"], "not_executed");
    assert_eq!(visits.load(Ordering::Acquire), 1);
    assert_eq!(
        client.call("adl_task", json!({"task_id":"invalid-task"}))["error"]["code"],
        "E_TARGET_NOT_FOUND"
    );
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_semantic_cursor_is_budgeted_redacted_and_session_bound() {
    let fixture = HttpFixture::start(|_, _| {
        let mut html = String::from("<!doctype html><link rel=icon href='data:,'>");
        for row in 0..24 {
            use std::fmt::Write as _;
            write!(html, "<button>項目 {row:02} sample@example.test</button>").unwrap();
        }
        ("text/html; charset=utf-8", html.into_bytes())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("cursor.json");
    std::fs::write(
        &config,
        json!({
            "browserOrigins":[fixture.origin], "allowLoopback":true,
            "browserExecutable":std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap()),
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], directory.path());
    client.initialize();
    let open = json!({"url":fixture.origin});
    let session = client.call("adl_open", open.clone())["session_id"].clone();
    let other = client.call("adl_open", open)["session_id"].clone();
    assert!(session.is_string() && other.is_string() && session != other);
    let mut reply = client.call(
        "adl_observe",
        json!({"session_id":session,"view":"semantic","byte_budget":1024}),
    );
    let first_token = reply["next_cursor"].as_str().unwrap().to_owned();
    for invalid in [
        json!({"session_id":other,"cursor":first_token}),
        json!({"session_id":session,"cursor":first_token,"byte_budget":1025}),
        json!({"session_id":session,"cursor":first_token,"view":"document"}),
    ] {
        assert_eq!(client.call("adl_observe", invalid)["error"]["code"], "E_INVALID_ARGUMENT");
    }
    let mut ids = std::collections::BTreeSet::new();
    let mut labels = Vec::new();
    for _ in 0..24 {
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["revision"], 1);
        let serialized = reply.to_string();
        assert!(serialized.len() <= 1024 && !serialized.contains("sample@example.test"));
        for row in reply["elements"].as_array().unwrap() {
            assert!(ids.insert(row["id"].as_str().unwrap().to_owned()));
            labels.push(row["name"].as_str().unwrap().to_owned());
        }
        let Some(cursor) = reply["next_cursor"].as_str() else {
            break;
        };
        reply = client.call("adl_observe", json!({"session_id":session,"cursor":cursor}));
    }
    assert_eq!(ids.len(), 24);
    for (index, name) in labels.iter().enumerate() {
        assert!(name.starts_with(&format!("項目 {index:02}")), "{name}");
    }
    assert_eq!(
        client.call("adl_observe", json!({"session_id":session,"cursor":first_token}))["error"]["code"],
        "E_INVALID_ARGUMENT"
    );
    for session in [other, session] {
        assert_eq!(client.call("adl_close", json!({"session_id":session}))["closed"], true);
    }
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_structured_view_reads_structure_masks_personal_cells_and_never_acts() {
    let fixture = HttpFixture::start(|_, _| {
        let long = "Long paragraph word. ".repeat(40);
        let html = format!(r#"<!doctype html><meta charset="utf-8"><link rel="icon" href="data:,">
            <h2>Section title</h2><p>Intro <b>bold</b> text</p><p>{long}</p>
            <table><tr><th>氏名</th><th>状態</th></tr><tr><td>架空 表子</td><td>完了</td></tr></table>
            <ul><li>One</li><li>Two</li></ul>
            <img alt="Chart of sales" width="10" height="10" src="data:image/gif;base64,R0lGODlhAQABAIAAAP8AAAAAACH5BAAAAAAALAAAAAABAAEAAAICRAEAOw==">
            <label for="n">Amount</label><input id="n" type="number" min="1" max="9" step="2" value="5">
            <div contenteditable="true" aria-label="Draft">typed words</div>
            <div data-adl-sensitive><p>CANARY_PROTECTED</p></div>
            <p>Shown<span hidden> hidden injected text</span></p>
            <button type="button">Plain button</button>"#);
        ("text/html; charset=utf-8", html.into_bytes())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("structured.json");
    std::fs::write(&config, json!({
        "browserOrigins":[fixture.origin],"allowLoopback":true,"browserJavaScript":true,
        "allowBrowserDomActions":true,
        "browserExecutable":std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap()),
    }).to_string()).unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], directory.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":fixture.origin}));
    let id = opened["session_id"].as_str().unwrap();
    let semantic = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    let semantic_ids: Vec<_> = semantic["elements"].as_array().unwrap().iter().map(|row| row["id"].clone()).collect();
    assert!(semantic["elements"].as_array().unwrap().iter().all(|row| !row["id"].as_str().unwrap().starts_with("rd-")));
    let slider = semantic["elements"].as_array().unwrap().iter().find(|row| row["role"] == "spinbutton").unwrap();
    assert_eq!((&slider["min"], &slider["max"], &slider["step"], &slider["value"]), (&json!(1), &json!(9), &json!(2), &json!("5")));

    let full = client.call("adl_observe", json!({"session_id":id,"view":"structured","byte_budget":32000}));
    assert_eq!(full["ok"], true, "{full}");
    assert_eq!(full["view"], "structured");
    let rows = full["elements"].as_array().unwrap();
    let find = |role: &str, name: &str| rows.iter().find(|row| row["role"] == role && row["name"] == name).unwrap_or_else(|| panic!("{role} {name}: {full}"));
    assert_eq!(find("heading", "Section title")["level"], 2);
    find("paragraph", "Intro bold text");
    assert_eq!(find("img", "Chart of sales")["actions"], json!([]));
    assert_eq!(find("textbox", "Draft")["value"], "typed words");
    assert_eq!(find("textbox", "Draft")["editable"], true);
    let table = rows.iter().find(|row| row["role"] == "table").unwrap();
    let row = rows.iter().find(|row| row["role"] == "row" && row["parent_id"] == table["id"] && row["name"].as_str().unwrap().contains("完了")).unwrap();
    assert_eq!(row["name"], "[redacted] | 完了");
    let masked = rows.iter().find(|row| row["role"] == "cell" && row["name"] == "[redacted]").unwrap();
    assert_eq!(masked["redaction_reasons"], json!(["personal_field"]));
    assert_eq!(masked["header"], "氏名");
    assert_eq!(masked["column"], 1);
    assert!(full["redactions"].as_u64().unwrap() >= 2, "{full}");
    let shown = rows.iter().find(|row| row["name"] == "Shown").unwrap();
    assert_eq!(shown["hidden_text"], true);
    let text = full.to_string();
    for banned in ["架空", "CANARY_PROTECTED", "hidden injected"] {
        assert!(!text.contains(banned), "{banned}: {full}");
    }
    // Controls keep their ids, and the long paragraph is clipped with its full length.
    let control_ids: Vec<_> = rows.iter().filter(|row| !row["id"].as_str().unwrap().starts_with("rd-")).map(|row| row["id"].clone()).collect();
    assert_eq!(control_ids, semantic_ids);
    assert_eq!(full["text_clipped"], true);
    let long = rows.iter().find(|row| row["name_truncated"] == true).unwrap();
    assert!(long["text_length"].as_u64().unwrap() > 160);
    let read = client.call("adl_observe", json!({"session_id":id,"text":{"element_id":long["id"],"length":8192}}));
    assert_eq!(read["text"]["total_length"], long["text_length"], "{read}");
    // No action may name a reading row.
    let attempt = client.call("adl_act", json!({"session_id":id,"expected_revision":full["revision"],"action":"click","element_id":shown["id"]}));
    assert_eq!(attempt["ok"], false, "{attempt}");
    // Lines, includes and paging keep every row.
    let lines = client.call("adl_observe", json!({"session_id":id,"view":"structured","format":"lines","include":["role","name","level","header"]}));
    let listing = lines["lines"].as_array().unwrap();
    assert!(listing.iter().any(|line| line.as_str().unwrap().contains("heading \"Section title\" level=2")), "{lines}");
    let mut seen = 0;
    let mut page = client.call("adl_observe", json!({"session_id":id,"view":"structured","byte_budget":1024}));
    loop {
        assert!(page.to_string().len() <= 1024, "{page}");
        seen += page["elements"].as_array().unwrap().len();
        let Some(cursor) = page["next_cursor"].as_str().map(str::to_owned) else { break };
        page = client.call("adl_observe", json!({"session_id":id,"cursor":cursor,"byte_budget":1024}));
    }
    assert_eq!(seen, rows.len());
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_observation_scope_delta_and_full_text() {
    let fixture = HttpFixture::start(|headers, _| {
        if headers.starts_with("GET /replacement ") {
            return ("text/html; charset=utf-8", b"<button>Replacement</button>".to_vec());
        }
        let long_text = "本文🧪 public@example.test ".repeat(90);
        let html = format!(r#"<!doctype html><link rel="icon" href="data:,">
            <section aria-label="Group A">
            <button id="trigger" type="button">Change public label</button>
            <button id="mutable" type="button">Original entry</button></section>
            <section aria-label="Group B"><button>Outside entry</button></section>
            <p>{long_text}</p>
            <script>document.querySelector('#trigger').onclick = () =>
                document.querySelector('#mutable').textContent = 'Updated entry';</script>"#);
        ("text/html; charset=utf-8", html.into_bytes())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("observations.json");
    std::fs::write(&config, json!({
        "browserOrigins":[fixture.origin],"allowLoopback":true,"browserJavaScript":true,
        "allowBrowserDomActions":true,
        "browserExecutable":std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap()),
    }).to_string()).unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], directory.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":fixture.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let id = opened["session_id"].as_str().unwrap();
    let located = client.call("adl_observe", json!({"session_id":id,"view":"semantic",
        "locator":{"by":"role","role":"button","name":"Change public label"}}));
    let locator_id = located["elements"][0]["id"].as_str().unwrap_or_else(|| panic!("{located}"));
    let read_located = client.call("adl_observe", json!({"session_id":id,"text":{"element_id":locator_id}}));
    assert_eq!(read_located["text"]["content"], "Change public label", "{read_located}");
    let document = client.call("adl_observe", json!({"session_id":id,"byte_budget":1024}));
    assert_eq!(document["truncated"], true, "{document}");
    let mut order = String::new();
    let mut next = Some(0);
    for _ in 0..20 {
        let Some(offset) = next else { break };
        let read = client.call("adl_observe", json!({"session_id":id,"byte_budget":1024,
            "text":{"element_id":"e1","offset":offset,"length":4096}}));
        assert_eq!(read["ok"], true, "{read}");
        assert!(read.to_string().len() <= 1024);
        let part = read["text"]["content"].as_str().unwrap();
        order.push_str(part);
        next = read["text"]["next_offset"].as_u64();
        if let Some(next) = next {
            assert_eq!(next, offset + part.encode_utf16().count() as u64);
        }
    }
    assert!(next.is_none() && order.contains("本文🧪 [redacted]") && order.ends_with("[redacted]"));
    assert!(!order.contains("public@example.test"));
    let full = client.call("adl_observe", json!({"session_id":id,"view":"semantic"}));
    let rows = full["elements"].as_array().unwrap();
    let group = rows.iter().find(|row| row["name"] == "Group A").unwrap();
    let trigger = rows.iter().find(|row| row["name"] == "Change public label").unwrap();
    let original = rows.iter().find(|row| row["name"] == "Original entry").unwrap();
    let scope = format!("role:button,within:{}", group["id"].as_str().unwrap());
    let scoped = client.call("adl_observe", json!({"session_id":id,"scope":scope}));
    assert_eq!(scoped["elements"].as_array().unwrap().len(), 2, "{scoped}");
    assert!(!scoped.to_string().contains("Outside entry"));
    let compact = client.call("adl_observe", json!({"session_id":id,"scope":scope,
        "format":"compact","include":[" NAME ","name"]}));
    assert_eq!(compact["elements"], json!([{"name":"Change public label"},{"name":"Original entry"}]),
        "{compact}");
    let projected = client.call("adl_observe", json!({"session_id":id,"scope":scope,
        "format":"json","include":["name"]}));
    assert_eq!(projected, compact);
    let lines = client.call("adl_observe", json!({"session_id":id,"scope":scope,
        "format":"lines","byte_budget":1024,"include":["id","role","name"]}));
    let rows = lines["lines"].as_array().unwrap_or_else(|| panic!("{lines}"));
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0],
        format!("{} button \"Change public label\"", trigger["id"].as_str().unwrap())
    );
    assert!(lines.get("elements").is_none() && lines.to_string().len() <= 1024, "{lines}");
    let delta = client.call("adl_observe", json!({"session_id":id,"scope":scope,
        "since_revision":full["revision"],"representation":"delta"}));
    assert_eq!(delta["changes"], json!([]), "{delta}");
    let action = client.call("adl_act", json!({"session_id":id,"action":"click",
        "element_id":trigger["id"],"expected_revision":full["revision"]}));
    assert_eq!(action["ok"], true, "{action}");
    let delta = client.call("adl_observe", json!({"session_id":id,
        "view":"semantic","scope":"role:button","since_revision":full["revision"],"representation":"delta"}));
    let changes = delta["changes"].as_array().unwrap_or_else(|| panic!("{delta}"));
    assert!(changes.iter().any(|change| change["element"]["name"] == "Updated entry"), "{delta}");
    assert!(changes.iter().any(|change| change["op"] == "removed" && change["id"] == original["id"]));
    assert!(!changes.iter().any(|change| change["id"] == trigger["id"]), "{delta}");
    let formatted_delta = client.call("adl_observe", json!({"session_id":id,
        "scope":"role:button","since_revision":full["revision"],"representation":"delta",
        "format":"lines","include":["id","role","name"]}));
    let rows = formatted_delta["lines"].as_array().unwrap_or_else(|| panic!("{formatted_delta}"));
    assert!(rows.iter().any(|row| row.as_str().unwrap().contains("\"Updated entry\"")));
    assert!(rows.iter().any(|row| *row == format!("- {}", original["id"].as_str().unwrap())));
    let unchanged = client.call("adl_observe", json!({"session_id":id,
        "text":{"element_id":trigger["id"]}}));
    assert_eq!(unchanged["text"]["content"], "Change public label", "{unchanged}");
    let visible = client.call("adl_wait", json!({"session_id":id,"timeout_ms":1000,
        "condition":{"element_id":trigger["id"],"state":"visible"}}));
    assert_eq!(visible["ok"], true, "{visible}");
    let ahead = client.call("adl_observe", json!({"session_id":id,"since_revision":99,"view":"semantic"}));
    assert_eq!(ahead["error"]["code"], "E_INVALID_ARGUMENT", "{ahead}");
    let navigated = client.call("adl_act", json!({"session_id":id,"action":"navigate",
        "url":format!("{}/replacement",fixture.origin),"expected_revision":delta["revision"]}));
    assert_eq!(navigated["ok"], true, "{navigated}");
    let reset = client.call("adl_observe", json!({"session_id":id,"view":"semantic",
        "since_revision":delta["revision"],"representation":"delta"}));
    assert_eq!(reset["reset"], true, "{reset}");
    assert_eq!(reset["representation"], "full");
    assert!(reset.to_string().contains("Replacement"));

    let document = client.call("adl_observe", json!({"session_id":id}));
    let reload = client.call("adl_act", json!({"session_id":id,"action":"navigate",
        "url":format!("{}/replacement",fixture.origin),"expected_revision":document["revision"]}));
    assert_eq!(reload["ok"], true, "{reload}");
    let reload_delta = client.call("adl_observe", json!({"session_id":id,"view":"document",
        "since_revision":document["revision"],"representation":"delta"}));
    assert_eq!(reload_delta["reset"], true, "{reload_delta}");
    assert_eq!(reload_delta["representation"], "full");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_observation_document_budget_accounts_for_a_revision_digit() {
    use std::sync::{Arc, Mutex};

    let text = Arc::new(Mutex::new("Initial view".to_owned()));
    let body = Arc::clone(&text);
    let fixture = HttpFixture::start(move |headers, _| {
        if headers.starts_with("GET /current ") {
            return ("text/plain", body.lock().unwrap().as_bytes().to_vec());
        }
        ("text/html", br#"<!doctype html><title>Document budget</title>
            <link rel="icon" href="data:,"><main id="observed">Initial view</main>
            <script>
              let waiting = false;
              setInterval(async () => {
                if (waiting) return;
                waiting = true;
                try {
                  observed.textContent = await (await fetch('/current')).text();
                } catch (_) {} finally { waiting = false; }
              }, 100);
            </script>"#.to_vec())
    });
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("budget.json");
    std::fs::write(&config, json!({
        "browserOrigins":[fixture.origin],"allowLoopback":true,"browserJavaScript":true,
        "browserExecutable":std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap()),
    }).to_string()).unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], directory.path());
    client.initialize();
    let opened = client.call("adl_open", json!({"url":fixture.origin}));
    assert_eq!(opened["revision"], 1, "{opened}");
    let id = opened["session_id"].as_str().unwrap();
    let mut observe = |budget: usize, revision: u64| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let result = client.call("adl_observe", json!({"session_id":id,"byte_budget":budget}));
            assert_eq!(result["ok"], true, "{result}");
            let received = result["revision"].as_u64().unwrap();
            assert!(received <= revision && Instant::now() < deadline, "{result}");
            if received == revision {
                return result;
            }
            thread::sleep(Duration::from_millis(40));
        }
    };
    observe(1024, 1);
    for n in 2..9 {
        *text.lock().unwrap() = format!("Observed public view number {n}");
        observe(1024, n);
    }
    *text.lock().unwrap() = "Nine public observations".to_owned();
    let previous = observe(1024, 9);
    assert_eq!(previous["truncated"], false, "{previous}");
    let old_len = previous["elements"][0]["value"].as_str().unwrap().len();
    let target_len = 1024 - (previous.to_string().len() - old_len);
    let padding = "ordinary data ".repeat(target_len.div_ceil(14));
    *text.lock().unwrap() = format!("{}x", &padding[..target_len - 1]);
    let result = observe(1024, 10);
    assert!(result.to_string().len() <= 1024, "{result}");
    assert_eq!(result["truncated"], true, "{result}");
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "requires a dedicated Xvfb display and ADL_NATIVE_TEST_CHROMIUM"]
fn native_visible_handoff_needs_approval_and_revokes_on_resume() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let command = Arc::new(AtomicBool::new(false));
    let enabled = Arc::clone(&command);
    let resumed = Arc::new(AtomicBool::new(false));
    let resume_probe = Arc::clone(&resumed);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let requests = Arc::clone(&recorded);
    let site = HttpFixture::with_response_headers(move |headers, body| {
        let request = headers.lines().next().unwrap();
        if request.starts_with("GET /manual-command ") {
            return ("text/plain", "", if enabled.load(Ordering::Acquire) { b"1" } else { b"0" }.to_vec());
        }
        if request.starts_with("GET /resume-command ") {
            return ("text/plain", "", if resume_probe.load(Ordering::Acquire) { b"1" } else { b"0" }.to_vec());
        }
        if request.starts_with("POST ") || request.starts_with("GET /save") {
            requests.lock().unwrap().push((request.to_owned(), headers.to_ascii_lowercase(), body.to_vec()));
        }
        let html = if request.starts_with("POST /sign-in ") {
            r#"<!doctype html><h1>Signed in manually</h1><form action="/save" method="post">
                <input name="entry" value="initial"><button type="submit">Save</button></form>
                <script>
                  document.cookie = 'adl_handoff_fixture=signed; Path=/; SameSite=Lax';
                  let probing = false;
                  const timer = setInterval(async () => {
                    if (probing) return;
                    probing = true;
                    try {
                      if ((await (await fetch('/resume-command')).text()) !== '1') return;
                      clearInterval(timer);
                      await fetch('/save?__adl_form_cookie_receipt=forged').catch(() => {});
                      await fetch('/after-resume', {method:'POST'}).catch(() => {
                        const result = document.createElement('p');
                        result.textContent = 'After-resume write blocked';
                        document.body.append(result);
                      });
                    } catch (_) {} finally {
                      probing = false;
                    }
                  }, 100);
                </script>"#
        } else if request.starts_with("POST /save ") {
            "<main>Saved after separate approval</main>"
        } else {
            r#"<!doctype html><h1>Visible sign-in fixture</h1>
                <form action="/sign-in" method="post"><input name="note" value="approved"></form>
                <script>
                  let submitted = false;
                  fetch('/unapproved', {method:'POST'}).catch(() => {});
                  setInterval(async () => {
                    if (submitted) return;
                    try {
                      if ((await(await fetch('/manual-command')).text()) === '1' && !submitted) {
                        submitted = true;
                        document.forms[0].requestSubmit();
                      }
                    } catch (_) {}
                  }, 100);
                </script>"#
        };
        let cookies = match (request.starts_with("POST /save "), body) {
            (true, b"entry=saved") => concat!(
                "Set-Cookie: adl_handoff_fixture=rotated; HttpOnly; Path=/; SameSite=Lax\r\n",
                "Set-Cookie: scoped_fixture=path; HttpOnly; Path=/save\r\n",
                "Set-Cookie: other_fixture=wrong; HttpOnly; Path=/other\r\n",
            ),
            (true, b"entry=rotated") => concat!(
                "Set-Cookie: adl_handoff_fixture=; Max-Age=0; HttpOnly; Path=/\r\n",
                "Set-Cookie: scoped_fixture=; Max-Age=0; HttpOnly; Path=/save\r\n",
            ),
            _ => "",
        };
        ("text/html", cookies, html.as_bytes().to_vec())
    });
    const EPOCH: &str = "11111111-1111-4111-8111-111111111111";
    let token = "M".repeat(43);
    let proof_header = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let decision = Arc::new(Mutex::new("pending"));
    let broker_status = Arc::clone(&decision);
    let broker_events = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::clone(&broker_events);
    let mut entry = Value::Null;
    let broker = HttpFixture::start(move |headers, body| {
        assert!(headers.to_ascii_lowercase().contains(&proof_header));
        let request = headers.lines().next().unwrap();
        let mut decision = broker_status.lock().unwrap();
        if request.starts_with("POST /v1/requests ") {
            entry = serde_json::from_slice(body).unwrap();
            events.lock().unwrap().push(entry["summary"]["action"].as_str().unwrap().to_owned());
            *decision = "pending";
        }
        let consumed = request.starts_with("DELETE ") && *decision == "approved";
        if consumed {
            *decision = "consumed";
        }
        ("application/json", json!({"v":1,"request_id":entry["request_id"],"binding":entry["binding"],
            "expires_at":entry["expires_at"],"status":*decision,"consumed_now":consumed}).to_string().into_bytes())
    });
    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, EPOCH);
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    create_managed_descriptor(&descriptor, &json!({"schemaVersion":2,"enabled":true,"owner":"fixture",
        "generation":"g1","cwd":dir.path(),"env":{
            "ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":EPOCH,
            "ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":EPOCH,
            "ADL_BROWSER_EXECUTABLE":chromium,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
            "ADL_MCP_RUNTIME_SETTINGS":r#"{"browserHeadless":false}"#,
            "ADL_MCP_PERMISSIONS":json!({"allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask"}).to_string()
        }}));
    let mut client = Client::launch(&[OsStr::new("--managed"), descriptor.as_os_str()], dir.path());
    client.initialize();
    let tools = client.rpc("tools/list", json!({}));
    assert!(tools["result"]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "adl_handoff"));
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let id = opened["session_id"].as_str().unwrap();
    let pause = json!({"session_id":id,"command":"pause"});
    let pending = client.call("adl_handoff", pause.clone());
    assert_eq!(pending["error"]["code"], "E_APPROVAL_REQUIRED", "{pending}");
    assert_eq!(client.call("adl_handoff", pause.clone())["request_id"], pending["request_id"]);
    assert_eq!(broker_events.lock().unwrap().as_slice(), ["handoff"]);
    assert!(recorded.lock().unwrap().is_empty());
    *decision.lock().unwrap() = "approved";
    let incorrect = client.call("adl_act", json!({"session_id":id,"action":"commit",
        "expected_revision":opened["revision"],"confirmation_id":pending["request_id"]}));
    assert_eq!(incorrect["error"]["code"], "E_POLICY_DENIED", "{incorrect}");
    let paused = client.call("adl_handoff", pause);
    assert_eq!(paused["paused"], true, "{paused}");
    assert!(paused["manual_network_expires_at"].as_str().is_some());
    let denied = client.call("adl_act", json!({"session_id":id,"action":"navigate",
        "expected_revision":paused["revision"],"url":site.origin}));
    assert_eq!(denied["error"]["code"], "E_POLICY_DENIED", "{denied}");
    command.store(true, Ordering::Release);
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        let current = client.call("adl_observe", json!({"session_id":id}));
        if current["ok"] == true && current.to_string().contains("Signed in manually") {
            break;
        }
        assert!(Instant::now() < until, "{current}");
        thread::sleep(Duration::from_millis(60));
    }
    let resume = client.call("adl_handoff", json!({"session_id":id,"command":"resume"}));
    assert_eq!(resume["paused"], false, "{resume}");
    resumed.store(true, Ordering::Release);
    let until = Instant::now() + Duration::from_secs(12);
    let after_resume = loop {
        let current = client.call("adl_observe", json!({"session_id":id}));
        if current["ok"] == true && current.to_string().contains("After-resume write blocked") {
            break current;
        }
        assert!(Instant::now() < until, "{current}");
        thread::sleep(Duration::from_millis(60));
    };
    assert_eq!(recorded.lock().unwrap().len(), 1);
    let forms = client.call("adl_forms", json!({"session_id":id}));
    let form = client.call("adl_prepare_form", json!({"session_id":id,"expected_revision":after_resume["revision"],
        "selector":forms["forms"][0]["selector"],"fields":[{"name":"entry","value":"saved"}]}));
    assert_eq!(form["status"], "pending", "{form}");
    *decision.lock().unwrap() = "approved";
    let saved = client.call("adl_act", json!({"session_id":id,"expected_revision":after_resume["revision"],
        "action":"commit","confirmation_id":form["confirmation_id"]}));
    assert_eq!(saved["status"], "sent", "{saved}");
    for entry in ["rotated", "expired"] {
        let current = client.call("adl_observe", json!({"session_id":id}));
        assert_eq!(current["ok"], true, "{current}");
        let form = client.call("adl_prepare_form", json!({"session_id":id,
            "expected_revision":current["revision"],"selector":forms["forms"][0]["selector"],
            "fields":[{"name":"entry","value":entry}]}));
        assert_eq!(form["status"], "pending", "{form}");
        *decision.lock().unwrap() = "approved";
        let reply = client.call("adl_act", json!({"session_id":id,"expected_revision":current["revision"],
            "action":"commit","confirmation_id":form["confirmation_id"]}));
        assert_eq!(reply["status"], "sent", "{entry}: {reply}; requests: {:?}", recorded.lock().unwrap());
    }
    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.len(), 4, "{recorded:?}");
    assert!(recorded[0].0.starts_with("POST /sign-in "));
    assert!(recorded[0].1.contains("\r\norigin: null\r\n"), "{recorded:?}");
    assert_eq!(recorded[0].2, b"note=approved");
    assert!(recorded[1].0.starts_with("POST /save "));
    assert!(recorded[1].1.contains("cookie: adl_handoff_fixture=signed"), "{recorded:?}");
    assert_eq!(recorded[1].2, b"entry=saved");
    assert!(recorded[2].0.starts_with("POST /save "));
    assert!(recorded[2].1.contains("adl_handoff_fixture=rotated"), "{recorded:?}");
    assert!(recorded[2].1.contains("scoped_fixture=path"), "{recorded:?}");
    assert!(!recorded[2].1.contains("other_fixture="), "{recorded:?}");
    assert_eq!(recorded[2].2, b"entry=rotated");
    assert!(recorded[3].0.starts_with("POST /save "));
    assert!(!recorded[3].1.contains("\r\ncookie:"), "{recorded:?}");
    assert_eq!(recorded[3].2, b"entry=expired");
}

fn context_session(site: &HttpFixture, dir: &Path) -> (Client, Value) {
    let config = dir.join("control-context.json");
    let chromium = std::path::PathBuf::from(std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").unwrap());
    std::fs::write(
        &config,
        json!({
            "allowLoopback":true, "browserExecutable":chromium, "browserOrigins":[site.origin],
            "browserJavaScript":true, "allowBrowserDomActions":true,
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::launch(&[OsStr::new("--config"), config.as_os_str()], dir);
    client.initialize();
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    (client, opened["session_id"].clone())
}

fn context_row(snapshot: &Value, name: &str) -> Value {
    snapshot["elements"].as_array().unwrap().iter()
        .find(|row| row["name"] == name).unwrap_or_else(|| panic!("{name}: {snapshot}")).clone()
}

fn context_has(row: &Value, action: &str) -> bool {
    row["actions"].as_array().unwrap().contains(&json!(action))
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_dialog_and_search_form_facts_reach_the_action_classifier() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    let flip = Arc::new(AtomicBool::new(false));
    let served = Arc::clone(&flip);
    let site = HttpFixture::start(move |headers, _| {
        if headers.lines().next().is_some_and(|line| line.contains("GET /flip ")) {
            return ("text/plain", if served.load(Ordering::Acquire) { "on" } else { "off" }.into());
        }
        ("text/html", r#"<!doctype html><meta charset="utf-8"><title>Dialog context fixture</title>
            <link rel="icon" href="data:,">
            <div role="dialog" aria-labelledby="t"><h2 id="t">Delete this item?</h2><button type="button">OK</button></div>
            <div role="alertdialog"><h2>削除しますか？</h2><button type="button">はい</button></div>
            <div role="dialog" aria-label="Welcome" id="welcome"><button type="button">Continue</button></div>
            <button type="button">Yes</button>
            <form role="search"><input type="text" name="x" aria-label="Find"><button type="button">Submit query</button></form>
            <form><input type="text" name="notes" aria-label="Notes"><button type="button">Submit form</button></form>
            <p id="receipt">Nothing pressed</p>
            <script>
              for (const button of document.querySelectorAll('button'))
                button.addEventListener('click', () => receipt.textContent = 'Pressed ' + button.textContent);
              setInterval(() => fetch('/flip').then(r => r.text()).then(text => {
                if (text === 'on' && document.title !== 'Flipped') {
                  document.querySelector('#welcome').setAttribute('aria-label', 'Delete this item?');
                  document.title = 'Flipped';
                  receipt.textContent = 'Flipped dialog';
                }
              }).catch(() => {}), 50);
            </script>"#.as_bytes().to_vec())
    });
    let dir = tempfile::tempdir().unwrap();
    let (mut client, sid) = context_session(&site, dir.path());
    let observe = |client: &mut Client| client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}));
    let act = |client: &mut Client, row: &Value, revision: &Value| client.call("adl_act", json!({
        "session_id":sid,"action":"click","element_id":row["id"],"expected_revision":revision}));
    let first = observe(&mut client);
    assert_eq!(first["ok"], true, "{first}");
    let row = context_row(&first, "Submit form");
    assert!(!context_has(&row, "click"), "{row}");
    let denied = act(&mut client, &row, &first["revision"]);
    assert_eq!(denied["error"]["code"], "E_POLICY_DENIED", "{denied}");
    // The confirm button of a Delete dialog is consequential only through that verb: it is offered
    // and runs contained (see the end of this test).
    for name in ["OK", "はい", "Continue", "Yes", "Submit query"] {
        assert!(context_has(&context_row(&first, name), "click"), "{name}: {first}");
    }
    let continue_row = context_row(&first, "Continue");
    // The dialog is renamed after observation: the old proof must not be honoured.
    flip.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.call("adl_observe", json!({"session_id":sid})).to_string().contains("Flipped dialog") {
        assert!(Instant::now() < deadline, "the page never flipped");
        thread::sleep(Duration::from_millis(100));
    }
    let stale = act(&mut client, &continue_row, &first["revision"]);
    assert!(
        matches!(stale["error"]["code"].as_str(), Some("E_STALE_STATE" | "E_POLICY_DENIED")),
        "{stale}"
    );
    let live = observe(&mut client);
    // Under its new name the dialog makes the button a contained Delete confirmation.
    assert!(context_has(&context_row(&live, "Continue"), "click"), "{live}");
    // Unchanged controls remain usable, including a search-form submit label.
    let pressed = act(&mut client, &context_row(&live, "Yes"), &live["revision"]);
    assert_eq!(pressed["status"], "applied", "{pressed}");
    let live = observe(&mut client);
    let pressed = act(&mut client, &context_row(&live, "Submit query"), &live["revision"]);
    assert_eq!(pressed["status"], "applied", "{pressed}");
    assert!(pressed.get("contained").is_none(), "{pressed}");
    for name in ["OK", "はい"] {
        let live = observe(&mut client);
        let confirmed = act(&mut client, &context_row(&live, name), &live["revision"]);
        assert_eq!(confirmed["status"], "applied", "{name}: {confirmed}");
        assert_eq!(confirmed["contained"], true, "{name}: {confirmed}");
    }
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_browser_secret_labelled_fields_are_listed_without_value_and_never_filled() {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

    let flip = Arc::new(AtomicBool::new(false));
    let served = Arc::clone(&flip);
    let site = HttpFixture::start(move |headers, _| {
        if headers.lines().next().is_some_and(|line| line.contains("GET /flip ")) {
            return ("text/plain", if served.load(Ordering::Acquire) { "on" } else { "off" }.into());
        }
        ("text/html", r#"<!doctype html><meta charset="utf-8"><title>Secret label fixture</title>
            <link rel="icon" href="data:,">
            <input type="text" aria-label="API key" value="CANARY_API_VALUE">
            <label for="pin">暗証番号</label><input id="pin" type="text" aria-label="Reference" value="CANARY_PIN_VALUE">
            <input type="text" aria-label="Shipping address">
            <input type="text" aria-label="Notes">
            <p id="receipt">Waiting</p>
            <script>
              setInterval(() => fetch('/flip').then(r => r.text()).then(text => {
                if (text === 'on' && document.title !== 'Relabelled') {
                  document.querySelector('[aria-label="Notes"]').setAttribute('aria-label', 'Access token');
                  document.title = 'Relabelled';
                  receipt.textContent = 'Relabelled field';
                }
              }).catch(() => {}), 50);
            </script>"#.as_bytes().to_vec())
    });
    let dir = tempfile::tempdir().unwrap();
    let (mut client, sid) = context_session(&site, dir.path());
    let first = client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}));
    assert!(!first.to_string().contains("CANARY_"), "{first}");
    for name in ["API key", "Reference"] {
        let row = context_row(&first, name);
        assert_eq!(row["sensitive"], true, "{row}");
        assert_eq!(row["actions"], json!([]), "{row}");
        let blocked = client.call("adl_act", json!({"session_id":sid,"action":"fill",
            "element_id":row["id"],"expected_revision":first["revision"],"value":"reserved"}));
        assert_eq!(blocked["error"]["code"], "E_PRIVACY_BLOCKED", "{name}: {blocked}");
    }
    let document = client.call("adl_observe", json!({"session_id":sid}));
    assert!(!document.to_string().contains("CANARY_"), "{document}");
    let address = context_row(&first, "Shipping address");
    assert!(context_has(&address, "fill") && address.get("sensitive").is_none(), "{address}");
    let notes = context_row(&first, "Notes");
    assert!(context_has(&notes, "fill"), "{notes}");
    // A field relabelled with a secret label after observation is refused before dispatch.
    flip.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client.call("adl_observe", json!({"session_id":sid})).to_string().contains("Relabelled field") {
        assert!(Instant::now() < deadline, "the page never relabelled the field");
        thread::sleep(Duration::from_millis(100));
    }
    let refused = client.call("adl_act", json!({"session_id":sid,"action":"fill",
        "element_id":notes["id"],"expected_revision":first["revision"],"value":"reserved"}));
    assert!(
        matches!(refused["error"]["code"].as_str(), Some("E_STALE_STATE" | "E_PRIVACY_BLOCKED")),
        "{refused}"
    );
    let live = client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}));
    let relabelled = context_row(&live, "Access token");
    assert_eq!(relabelled["sensitive"], true, "{relabelled}");
    let fresh = client.call("adl_act", json!({"session_id":sid,"action":"fill",
        "element_id":relabelled["id"],"expected_revision":live["revision"],"value":"reserved"}));
    assert_eq!(fresh["error"]["code"], "E_PRIVACY_BLOCKED", "{fresh}");
    let allowed = context_row(&live, "Shipping address");
    let filled = client.call("adl_act", json!({"session_id":sid,"action":"fill",
        "element_id":allowed["id"],"expected_revision":live["revision"],"value":"Tokyo"}));
    assert_eq!(filled["status"], "applied", "{filled}");
}

// ---------------------------------------------------------------------------
// Workspace grants honoured as configured. Contract cases ported from the
// original server's tests/practical-defaults, default-access-browser,
// evaluation-permissions and extension-permissions-mcp suites.
// ---------------------------------------------------------------------------

const GRANT_EPOCH: &str = "22222222-2222-4222-8222-222222222222";

/// The defaults of package.json `contributes.configuration`.
fn default_workspace_grants() -> Value {
    json!({
        "browserOrigins":[], "browserResourceOrigins":[], "allowPersonalData":false,
        "desktopAppId":"", "desktopAppPath":"", "allowAllOperations":true,
        "operationMode":"standard", "allowPhysicalInput":true, "allowUnredactedImages":true,
        "allowLoopback":true, "allowPrivateNetwork":true, "allowAllBrowserOrigins":true,
        "allowAllApplications":true
    })
}

struct ManagedLaunch {
    _dir: tempfile::TempDir,
    control: std::path::PathBuf,
    client: Client,
}

/// Start the server the way the extension does: a trusted launch descriptor,
/// the operation control of the emergency stop, and the grants as JSON.
fn launch_managed(permissions: &Value, browser: Option<&OsStr>) -> ManagedLaunch {
    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, GRANT_EPOCH);
    let mut env = json!({"ADL_OPERATION_CONTROL":control,"ADL_OPERATION_EPOCH":GRANT_EPOCH,
        "ADL_NATIVE_BROWSER_JAVASCRIPT":"1","ADL_MCP_PERMISSIONS":permissions.to_string()});
    // Without a browser the launch names an absent one, so that no installed
    // browser is discovered and nothing is ever fetched.
    env["ADL_BROWSER_EXECUTABLE"] = match browser {
        Some(browser) => json!(browser.to_string_lossy()),
        None => json!(descriptor.with_file_name("absent-browser.exe")),
    };
    create_managed_descriptor(
        &descriptor,
        &json!({"schemaVersion":2,"enabled":true,"owner":"grant-fixture","generation":"g1",
            "cwd":dir.path(),"env":env}),
    );
    let mut client = Client::launch(
        &[OsStr::new("--managed"), descriptor.as_os_str()],
        dir.path(),
    );
    client.initialize();
    ManagedLaunch {
        _dir: dir,
        control,
        client,
    }
}

type Posts = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// A page whose buttons change the page only, save to their own origin, do a
/// consequential write, or try to write to another origin.
fn notes_site(other_origin: &str) -> (HttpFixture, Posts) {
    let posts = Posts::default();
    let received = posts.clone();
    let other = other_origin.to_owned();
    let site = HttpFixture::start(move |head, _| {
        let request = head.lines().next().unwrap().to_owned();
        if !request.starts_with("GET ") {
            received.lock().unwrap().push(request);
            return ("text/plain", b"stored by fixture".to_vec());
        }
        let page = r##"<!doctype html><title>Notes</title>
            <button id="plain" type="button">Show details</button>
            <button id="save" type="button">Update local</button>
            <button id="remove" type="button">Delete item</button>
            <button id="elsewhere" type="button">Mirror outside</button>
            <p id="result">ready</p><p id="asset">asset pending</p>
            <script>
            const result = document.querySelector("#result");
            const send = (url, label) => fetch(url, {
                method:"POST", headers:{"Content-Type":"application/json"},
                body:JSON.stringify({note:label}),
            }).then(response => response.text()).then(
                text => { result.textContent = label + ": " + text; },
                () => { result.textContent = label + " was blocked"; },
            );
            document.querySelector("#plain").onclick = () => { result.textContent = "details shown"; };
            document.querySelector("#save").onclick = () => send("/save", "save");
            document.querySelector("#remove").onclick = () => send("/delete", "delete");
            document.querySelector("#elsewhere").onclick = () => send("OTHER/collect", "mirror");
            </script><script src="OTHER/asset.js"></script>"##
            .replace("OTHER", &other);
        ("text/html; charset=utf-8", page.into_bytes())
    });
    (site, posts)
}

fn recording_site() -> (HttpFixture, Posts) {
    let requests = Posts::default();
    let received = requests.clone();
    let site = HttpFixture::start(move |head, _| {
        let request = head.lines().next().unwrap().to_owned();
        if !request.starts_with("GET ") {
            received.lock().unwrap().push(request);
        } else if request.starts_with("GET /asset.js ") {
            return (
                "text/javascript",
                br##"document.querySelector("#asset").textContent = "asset loaded";"##.to_vec(),
            );
        }
        (
            "text/html; charset=utf-8",
            b"<!doctype html><title>Other</title><p>Other origin</p>".to_vec(),
        )
    });
    (site, requests)
}

fn click_named(client: &mut Client, session: &str, name: &str) -> Value {
    let live = client.call(
        "adl_observe",
        json!({"session_id":session,"view":"semantic"}),
    );
    let target = live["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not observed: {live}"));
    client.call(
        "adl_act",
        json!({"action":"click","session_id":session,"element_id":target["id"],
            "expected_revision":live["revision"]}),
    )
}

fn offered_actions(client: &mut Client, session: &str, name: &str) -> Vec<String> {
    let live = client.call(
        "adl_observe",
        json!({"session_id":session,"view":"semantic"}),
    );
    live["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["name"] == name)
        .unwrap_or_else(|| panic!("{name} is not observed: {live}"))["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action.as_str().unwrap().to_owned())
        .collect()
}

fn await_page_text(client: &mut Client, session: &str, expected: &str) {
    let until = Instant::now() + Duration::from_secs(6);
    loop {
        let page = client.call("adl_observe", json!({"session_id":session}));
        if page.to_string().contains(expected) {
            return;
        }
        assert!(Instant::now() < until, "{expected:?} did not render: {page}");
        thread::sleep(Duration::from_millis(25));
    }
}

/// Replaces the operation control file by a state with a new epoch, as the
/// sidecar does for an emergency stop or a resume, and returns that state.
fn set_operation_state(control: &Path, stopped: bool) -> Value {
    let state = json!({"epoch": uuid::Uuid::new_v4().to_string(), "stopped": stopped});
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = adl_extension_core::read_operation_control_snapshot(control).unwrap();
        match adl_extension_core::write_operation_control(
            control,
            snapshot.as_ref().map(|(bytes, _)| bytes.as_slice()),
            state.to_string().as_bytes(),
            snapshot.as_ref().map_or(0o600, |(_, mode)| *mode),
            std::process::id(),
        ) {
            Ok(()) => return state,
            // The running server reads the file; on Windows that can hold up a replacement.
            Err(error) => assert!(Instant::now() < until, "{error}"),
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn stop_operations(control: &Path) {
    set_operation_state(control, true);
}

fn test_chromium() -> std::ffi::OsString {
    std::env::var_os("ADL_NATIVE_TEST_CHROMIUM")
        .expect("set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable")
}

// tests/default-access-browser.test.ts: "fresh defaults open an unregistered
// URL and allow its ordinary autosave"; tests/practical-defaults.test.ts:
// broad access needs no registration. The kept restrictions hold under the
// grants: a write to another origin is never sent, a session stays on the
// origin it opened, and the emergency stop revokes everything.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn default_grants_open_unregistered_loopback_and_save_without_approval() {
    let chromium = test_chromium();
    let (other, other_requests) = recording_site();
    let (site, posts) = notes_site(&other.origin);
    let ManagedLaunch {
        _dir,
        control,
        mut client,
    } = launch_managed(&default_workspace_grants(), Some(&chromium));

    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(capabilities["operation_mode"], "all", "{capabilities}");
    let permissions = &capabilities["permissions"];
    assert_eq!(permissions["all_operations"], true);
    assert_eq!(permissions["all_browser_origins"], true);
    assert_eq!(permissions["allow_loopback"], true);
    assert_eq!(permissions["allow_private_network"], true);
    assert_eq!(permissions["personal_data"], false);
    assert_eq!(permissions["browser_origins"], json!([]));
    assert_eq!(
        capabilities["adapters"]["browser"]["network_scope"],
        "all_http_origins"
    );
    // Nothing is registered, and nothing needs to be.
    assert_eq!(client.call("adl_targets", json!({}))["targets"], json!([]));

    let opened = client.call("adl_open", json!({"url":format!("{}/notes", site.origin)}));
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(opened["read_only"], false, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();

    // Static resources of other origins load under the broad origin grant.
    await_page_text(&mut client, &session, "asset loaded");

    // A same-origin save goes out once, without a confirmation step.
    let saved = click_named(&mut client, &session, "Update local");
    assert_eq!(saved["status"], "sent", "{saved}");
    assert_eq!(saved["result"]["http_status"], 200, "{saved}");
    assert!(saved.get("request_id").is_none(), "{saved}");
    await_page_text(&mut client, &session, "save: stored by fixture");
    assert_eq!(*posts.lock().unwrap(), ["POST /save HTTP/1.1"]);

    // So does a consequential one: the grant lifts the per-action gate.
    assert!(offered_actions(&mut client, &session, "Delete item").contains(&"click".to_owned()));
    let removed = click_named(&mut client, &session, "Delete item");
    assert_eq!(removed["status"], "sent", "{removed}");
    await_page_text(&mut client, &session, "delete: stored by fixture");
    assert_eq!(
        *posts.lock().unwrap(),
        ["POST /save HTTP/1.1", "POST /delete HTTP/1.1"]
    );

    // Every origin can be opened in a session of its own, and a session can navigate to another
    // origin itself: the result names the origin it moved to.
    let second = client.call("adl_open", json!({"url":other.origin}));
    assert_eq!(second["ok"], true, "{second}");
    let second_session = second["session_id"].as_str().unwrap().to_owned();
    await_page_text(&mut client, &second_session, "Other origin");
    let live = client.call("adl_observe", json!({"session_id":second_session}));
    let moved = client.call(
        "adl_act",
        json!({"action":"navigate","session_id":second_session,"url":format!("{}/notes", site.origin),
            "expected_revision":live["revision"]}),
    );
    assert_eq!(moved["ok"], true, "{moved}");
    assert_eq!(moved["origin"], site.origin.as_str(), "{moved}");
    await_page_text(&mut client, &second_session, "asset loaded");

    // A write to another origin is refused under every grant.
    let mirrored = click_named(&mut client, &session, "Mirror outside");
    assert_ne!(mirrored["status"], "sent", "{mirrored}");
    if mirrored.get("error").is_none() {
        await_page_text(&mut client, &session, "mirror was blocked");
    }
    assert!(other_requests.lock().unwrap().is_empty(), "{mirrored}");
    assert_eq!(posts.lock().unwrap().len(), 2);

    // The emergency stop still revokes the running server and its grants.
    stop_operations(&control);
    // Two browsers are closed on the way out, which can outlast one wait.
    assert!(
        (0..4).any(|_| client.await_exit()),
        "the stop must end the managed server"
    );
    assert_eq!(posts.lock().unwrap().len(), 2);
}

// tests/default-access-browser.test.ts: "broad read-only navigation ...
// without granting writes or physical input"; tests/evaluation-permissions.
// test.ts: "read_only refuses every browser mutation ... but not navigation";
// operationMode decides when allowAllOperations is off.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn operation_mode_decides_when_all_operations_is_off() {
    let chromium = test_chromium();
    for mode in ["read_only", "standard", "ask"] {
        let (other, other_requests) = recording_site();
        let (site, posts) = notes_site(&other.origin);
        let mut grants = default_workspace_grants();
        grants["allowAllOperations"] = json!(false);
        grants["operationMode"] = json!(mode);
        let ManagedLaunch {
            _dir,
            control: _control,
            mut client,
        } = launch_managed(&grants, Some(&chromium));
        let capabilities = client.call("adl_capabilities", json!({}));
        assert_eq!(capabilities["permissions"]["all_operations"], false);
        assert_eq!(capabilities["permissions"]["all_browser_origins"], true);
        // Without an approval host, ask works like standard: writes stay refused.
        let ordinary = mode != "read_only";
        let expected_mode = if ordinary { "explicit_configuration" } else { "read_only" };
        assert_eq!(capabilities["operation_mode"], expected_mode, "{mode}: {capabilities}");

        // Broad origins still open unregistered sites in every tier.
        let opened = client.call("adl_open", json!({"url":site.origin}));
        assert_eq!(opened["ok"], true, "{mode}: {opened}");
        assert_eq!(opened["read_only"], !ordinary, "{mode}: {opened}");
        let session = opened["session_id"].as_str().unwrap().to_owned();

        if ordinary {
            // Ordinary controls work; the page's save request is not sent.
            let shown = click_named(&mut client, &session, "Show details");
            assert_eq!(shown["status"], "applied", "{shown}");
            await_page_text(&mut client, &session, "details shown");
            let saved = click_named(&mut client, &session, "Update local");
            assert_ne!(saved["status"], "sent", "{saved}");
            await_page_text(&mut client, &session, "save was blocked");
            // A Delete button is not requested and not sent: it runs contained, with the
            // network closed, and its write never leaves the page.
            assert!(
                offered_actions(&mut client, &session, "Delete item").contains(&"click".to_owned())
            );
            let removed = click_named(&mut client, &session, "Delete item");
            assert_eq!(removed["status"], "applied", "{mode}: {removed}");
            assert_eq!(removed["contained"], true, "{mode}: {removed}");
            assert_eq!(removed["blocked_reason"], "requires_ask_mode", "{mode}: {removed}");
            assert_eq!(removed["write_blocked"], true, "{mode}: {removed}");
            await_page_text(&mut client, &session, "delete was blocked");
        } else {
            for name in ["Show details", "Update local", "Delete item"] {
                assert!(
                    !offered_actions(&mut client, &session, name).contains(&"click".to_owned()),
                    "{mode} {name}"
                );
                let refused = click_named(&mut client, &session, name);
                assert_eq!(refused["error"]["code"], "E_POLICY_DENIED", "{mode}: {refused}");
            }
        }
        // Navigation inside the opened origin is never a mutation.
        let live = client.call("adl_observe", json!({"session_id":session}));
        let moved = client.call(
            "adl_act",
            json!({"action":"navigate","session_id":session,
                "url":format!("{}/next", site.origin),"expected_revision":live["revision"]}),
        );
        assert_eq!(moved["ok"], true, "{mode}: {moved}");
        assert!(posts.lock().unwrap().is_empty(), "{mode}");
        assert!(other_requests.lock().unwrap().is_empty(), "{mode}");
    }
}

// tests/evaluation-permissions.test.ts: "core URL admission checks origin/
// network grants before opening even with broad operations"; browserOrigins
// decides when allowAllBrowserOrigins is off, for documents and resources.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn registered_origins_decide_when_all_browser_origins_is_off() {
    let chromium = test_chromium();
    let (other, other_requests) = recording_site();
    let (site, posts) = notes_site(&other.origin);
    let mut grants = default_workspace_grants();
    grants["allowAllBrowserOrigins"] = json!(false);
    grants["browserOrigins"] = json!([site.origin]);
    let ManagedLaunch {
        _dir,
        control: _control,
        mut client,
    } = launch_managed(&grants, Some(&chromium));
    let capabilities = client.call("adl_capabilities", json!({}));
    assert_eq!(capabilities["permissions"]["all_browser_origins"], false);
    assert_eq!(capabilities["permissions"]["all_operations"], true);
    assert_eq!(
        capabilities["adapters"]["browser"]["network_scope"],
        "explicit_http_origins"
    );
    let targets = client.call("adl_targets", json!({}));
    assert_eq!(targets["targets"].as_array().unwrap().len(), 1, "{targets}");
    assert_eq!(targets["targets"][0]["origin"], site.origin);
    let refused = client.call("adl_open", json!({"url":other.origin}));
    assert_eq!(refused["error"]["code"], "E_POLICY_DENIED", "{refused}");
    let opened = client.call("adl_open", json!({"url":site.origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    // The operation grant still saves on the granted origin...
    let saved = click_named(&mut client, &session, "Update local");
    assert_eq!(saved["status"], "sent", "{saved}");
    await_page_text(&mut client, &session, "save: stored by fixture");
    assert_eq!(*posts.lock().unwrap(), ["POST /save HTTP/1.1"]);
    // ...and never reaches an origin that is not granted, even to read.
    let page = client.call("adl_observe", json!({"session_id":session}));
    assert!(page.to_string().contains("asset pending"), "{page}");
    assert!(other_requests.lock().unwrap().is_empty());
}

// tests/default-access-browser.test.ts: "explicit loopback denial survives the
// broad origin defaults"; the private-network setting; tests/policy.test.ts:
// metadata addresses stay closed; tests/extension-permissions-mcp.test.ts:
// malformed or empty permissions grant no target access;
// tests/evaluation-permissions.test.ts: operations never widen the origins.
#[test]
fn network_settings_and_malformed_grants_are_enforced_before_any_browser_starts() {
    let open = |grants: Value, url: &str| {
        let mut launch = launch_managed(&grants, None);
        launch.client.call("adl_open", json!({"url":url}))
    };
    let denied = |grants: Value, url: &str| {
        let reply = open(grants, url);
        assert_eq!(reply["error"]["code"], "E_POLICY_DENIED", "{url}: {reply}");
    };
    // Admitted URLs get past the policy and fail only for want of a browser.
    let admitted = |grants: Value, url: &str| {
        let reply = open(grants, url);
        assert_ne!(reply["error"]["code"], "E_POLICY_DENIED", "{url}: {reply}");
        assert_ne!(reply["ok"], true, "{url}: {reply}");
    };
    let with = |key: &str, value: bool| {
        let mut grants = default_workspace_grants();
        grants[key] = json!(value);
        grants
    };
    for url in [
        "https://example.com/",
        "http://127.0.0.1:32145/path",
        "http://192.168.1.2/path",
        "http://10.1.2.3:8080/",
    ] {
        admitted(default_workspace_grants(), url);
    }
    denied(with("allowLoopback", false), "http://127.0.0.1:32145/");
    admitted(with("allowLoopback", false), "http://192.168.1.2/");
    denied(with("allowPrivateNetwork", false), "http://192.168.1.2/");
    denied(with("allowPrivateNetwork", false), "http://10.1.2.3:8080/");
    admitted(with("allowPrivateNetwork", false), "http://127.0.0.1:32145/");
    denied(with("allowAllBrowserOrigins", false), "https://example.com/");
    for url in [
        "http://169.254.169.254/latest/meta-data",
        "http://localhost:32145/",
        "http://0.0.0.0/",
        "file:///etc/passwd",
    ] {
        denied(default_workspace_grants(), url);
    }
    // Operations never widen the origins: only the granted one is admitted.
    let exact = json!({"browserOrigins":["http://127.0.0.1:8123"],"allowLoopback":true,
        "allowAllOperations":true});
    admitted(exact.clone(), "http://127.0.0.1:8123/path");
    denied(exact, "http://127.0.0.1:8124/");

    for permissions in [
        json!(""),
        json!("{"),
        json!({"allowAllOperations":"true","allowAllBrowserOrigins":true}).to_string().into(),
        json!({"allowAllOperations":true,"allowAllBrowserOrigins":true,
            "browserOrigins":["https://example.com/path"]})
        .to_string()
        .into(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
        let control = descriptor.with_file_name("operation.json");
        create_operation_control(&control, GRANT_EPOCH);
        create_managed_descriptor(
            &descriptor,
            &json!({"schemaVersion":2,"enabled":true,"owner":"grant-fixture","generation":"g1",
                "cwd":dir.path(),"env":{"ADL_OPERATION_CONTROL":control,
                    "ADL_OPERATION_EPOCH":GRANT_EPOCH,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
                    "ADL_MCP_PERMISSIONS":permissions}}),
        );
        let mut client = Client::launch(
            &[OsStr::new("--managed"), descriptor.as_os_str()],
            dir.path(),
        );
        client.initialize();
        let capabilities = client.call("adl_capabilities", json!({}));
        assert_eq!(capabilities["permissions"]["all_operations"], false, "{permissions}");
        assert_eq!(capabilities["permissions"]["all_browser_origins"], false);
        assert_eq!(capabilities["operation_mode"], "read_only");
        assert_eq!(client.call("adl_targets", json!({}))["targets"], json!([]));
        assert_eq!(
            client.call("adl_open", json!({"url":"https://example.com/"}))["error"]["code"],
            "E_POLICY_DENIED"
        );
    }
}

// An untrusted workspace is never launched: the extension refuses readiness
// and marks the descriptor disabled. Whatever grants it carries, the runtime
// refuses to start from it.
#[test]
fn a_disabled_launch_descriptor_grants_nothing_whatever_it_carries() {
    let dir = tempfile::tempdir().unwrap();
    let descriptor = dir.path().canonicalize().unwrap().join("launch.json");
    let control = descriptor.with_file_name("operation.json");
    create_operation_control(&control, GRANT_EPOCH);
    create_managed_descriptor(
        &descriptor,
        &json!({"schemaVersion":2,"enabled":false,"owner":"untrusted","generation":"g1",
            "cwd":dir.path(),"env":{"ADL_OPERATION_CONTROL":control,
                "ADL_OPERATION_EPOCH":GRANT_EPOCH,"ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
                "ADL_MCP_PERMISSIONS":default_workspace_grants().to_string()}}),
    );
    let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
    let output = Command::new(executable)
        .arg("--managed")
        .arg(&descriptor)
        .env("PATH", "")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

// The default settings reach a public HTTPS site that is not registered.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM and ADL_NATIVE_TEST_PUBLIC_ORIGIN to test public HTTPS"]
fn default_grants_open_an_unregistered_public_https_page() {
    let origin = std::env::var("ADL_NATIVE_TEST_PUBLIC_ORIGIN").unwrap();
    let chromium = test_chromium();
    let mut launch = launch_managed(&default_workspace_grants(), Some(&chromium));
    assert_eq!(launch.client.call("adl_targets", json!({}))["targets"], json!([]));
    let opened = launch.client.call("adl_open", json!({"url":origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    let observed = launch
        .client
        .call("adl_observe", json!({"session_id":opened["session_id"]}));
    assert!(
        observed["elements"][0]["value"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "{observed}"
    );
}

// `allowPersonalData` reaches the page text an agent reads: off, names and
// phone numbers are masked; on, they are readable. A credential stays masked
// either way.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn allow_personal_data_reveals_personal_text_but_never_credentials() {
    let chromium = test_chromium();
    let site = HttpFixture::start(|_, _| {
        (
            "text/html; charset=utf-8",
            "<!doctype html><title>Profile</title><p>氏名：架空 太郎</p>\
             <p>電話番号：090-1234-5678</p><p>password=CANARY_SECRET_123</p>"
                .as_bytes()
                .to_vec(),
        )
    });
    for allow in [false, true] {
        let mut grants = default_workspace_grants();
        grants["allowPersonalData"] = json!(allow);
        let ManagedLaunch { _dir, mut client, .. } = launch_managed(&grants, Some(&chromium));
        let capabilities = client.call("adl_capabilities", json!({}));
        assert_eq!(capabilities["permissions"]["personal_data"], allow, "{capabilities}");
        let opened = client.call("adl_open", json!({"url":site.origin}));
        assert_eq!(opened["ok"], true, "{opened}");
        let session = opened["session_id"].as_str().unwrap().to_owned();
        await_page_text(&mut client, &session, "氏名");
        let text = client
            .call("adl_observe", json!({"session_id":session}))
            .to_string();
        assert!(!text.contains("CANARY_SECRET_123"), "allow={allow}: {text}");
        assert_eq!(text.contains("架空 太郎"), allow, "allow={allow}: {text}");
        assert_eq!(text.contains("090-1234-5678"), allow, "allow={allow}: {text}");
    }
}

// Old redactElement/redactLink ported to the semantic rows: a link row shows where it leads
// without opaque path tokens or query secrets, and a select named for a person's data hides its
// choices and selected value (tests/privacy-cloud-keys.test.ts link cases, tests/japanese-privacy.test.ts
// 'personal choice labels and identifiers stay hidden').
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn native_semantic_rows_mask_link_destinations_and_personal_choices() {
    let site = HttpFixture::start(|_, _| {
        ("text/html; charset=utf-8", r#"<!doctype html><meta charset="utf-8"><title>Links</title>
            <link rel="icon" href="data:,">
            <a href="/reset/Zx81kQp2LmN4vR7tW0yB3cD5eF">Reset</a>
            <a href="/files/annual_report_2025_final_version">Report</a>
            <select aria-label="住所"><option value="13" selected>東京都</option><option value="27">大阪府</option></select>
            <select aria-label="Size"><option value="s">Small</option><option value="m" selected>Medium</option></select>"#
            .as_bytes().to_vec())
    });
    let dir = tempfile::tempdir().unwrap();
    let (mut client, sid) = context_session(&site, dir.path());
    let snapshot = client.call("adl_observe", json!({"session_id":sid,"view":"semantic"}));
    let text = snapshot.to_string();
    for hidden in ["Zx81kQp2", "東京都", "大阪府"] {
        assert!(!text.contains(hidden), "{hidden}: {text}");
    }
    assert_eq!(context_row(&snapshot, "Reset")["href"], "/reset/[redacted]");
    assert_eq!(context_row(&snapshot, "Report")["href"], "/files/annual_report_2025_final_version");
    let address = context_row(&snapshot, "住所");
    assert_eq!(address["redaction_reasons"], json!(["personal_field"]), "{address}");
    assert_eq!(address["value"], "[redacted]", "{address}");
    for option in address["options"].as_array().unwrap() {
        assert_eq!((&option["label"], &option["value"]), (&json!("[redacted]"), &json!("[redacted]")), "{address}");
    }
    let size = context_row(&snapshot, "Size");
    assert!(size.get("redaction_reasons").is_none(), "{size}");
    assert_eq!(size["value"], "m", "{size}");
    let labels: Vec<_> = size["options"].as_array().unwrap().iter().map(|o| o["label"].clone()).collect();
    assert_eq!(labels, [json!("Small"), json!("Medium")], "{size}");
    // The options query hides the personal select's choices too.
    let listed = client.call("adl_observe", json!({"session_id":sid,"options":{"element_id":address["id"]}}));
    assert!(!listed.to_string().contains("東京都"), "{listed}");
}
