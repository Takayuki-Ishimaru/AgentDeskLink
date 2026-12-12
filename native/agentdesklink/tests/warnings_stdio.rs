//! The agent is told why the native browser refused something: the `warnings` array of observations
//! and action results, their once-only delivery, and the `reason` of a failure.

use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};

const EPOCH: &str = "11111111-1111-4111-8111-111111111111";

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
}

impl Client {
    fn launch(descriptor: &Path, directory: &Path) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .current_dir(directory)
            .args([OsStr::new("--managed"), descriptor.as_os_str()])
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
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"warnings-test","version":"1"},"capabilities":{}}),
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
        let response = self
            .output
            .recv_timeout(Duration::from_secs(35))
            .expect("native MCP reply");
        assert_eq!(response["id"], id);
        response
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let wire = self.rpc("tools/call", json!({"name": name, "arguments":args}));
        serde_json::from_str(wire["result"]["content"][0]["text"].as_str().expect("tool content"))
            .unwrap()
    }

    /// The first element with this name, as an action the revision of `observe` allows.
    fn action(&mut self, session: &str, name: &str, action: &str) -> Value {
        let live = self.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
        let target = live["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|element| element["name"] == name)
            .unwrap_or_else(|| panic!("no {name}: {live}"));
        json!({"action":action,"session_id":session,"element_id":target["id"],"expected_revision":live["revision"]})
    }

    fn observe_text_until(&mut self, session: &str, expected: &str) {
        let until = Instant::now() + Duration::from_secs(8);
        loop {
            let page = self.call("adl_observe", json!({"session_id":session}));
            if page.to_string().contains(expected) {
                return;
            }
            assert!(Instant::now() < until, "{expected:?} did not render: {page}");
            thread::sleep(Duration::from_millis(40));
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

/// A site that answers every request itself, with any status.
struct Site {
    origin: String,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn start(
        mut serve: impl FnMut(&str, &[u8]) -> (&'static str, &'static str, Vec<u8>) + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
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
                let (status, content_type, body) = serve(&headers, &body);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Self { origin, stopped, worker: Some(worker) }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}

fn chromium() -> PathBuf {
    PathBuf::from(
        std::env::var_os("ADL_NATIVE_TEST_CHROMIUM")
            .expect("set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"),
    )
}

fn descriptor(directory: &Path, env: Value) -> PathBuf {
    let path = directory.canonicalize().unwrap().join("launch.json");
    let control = path.with_file_name("operation.json");
    adl_extension_core::write_operation_control(
        &control,
        None,
        json!({"epoch":EPOCH, "stopped":false}).to_string().as_bytes(),
        0o600,
        std::process::id(),
    )
    .unwrap();
    let mut env = env;
    env["ADL_OPERATION_CONTROL"] = json!(control);
    env["ADL_OPERATION_EPOCH"] = json!(EPOCH);
    env["ADL_BROWSER_EXECUTABLE"] = json!(chromium());
    if env.get("ADL_NATIVE_BROWSER_JAVASCRIPT").is_none() {
        env["ADL_NATIVE_BROWSER_JAVASCRIPT"] = json!("1");
    }
    adl_extension_core::write_config_descriptor(
        &path,
        None,
        json!({"schemaVersion":2,"enabled":true,"owner":"fixture","generation":"g1",
            "cwd":directory,"env":env})
        .to_string()
        .as_bytes(),
        0o600,
        std::process::id(),
    )
    .unwrap();
    path
}

const HOME: &str = r##"<!doctype html><link rel="icon" href="data:,"><title>Warnings fixture</title>
<img alt="" src="http://127.0.0.1:9/secret/logo.png?token=do-not-report">
<button type="button" id="update">Update local</button>
<button type="button" id="elsewhere">Update elsewhere</button>
<button type="button" id="ambiguous">Check payload</button>
<p id="result">ready</p>
<script>
  const result = document.querySelector("#result");
  const send = (url, init) => fetch(url, init).then(() => { result.textContent = "sent"; },
    () => { result.textContent = "refused"; });
  document.querySelector("#update").onclick = () => send("/save", {method: "POST",
    headers: {"Content-Type": "application/json"}, body: '{"note":"fixture"}'});
  document.querySelector("#elsewhere").onclick = () => send("http://127.0.0.1:9/elsewhere?secret=do-not-report",
    {method: "POST", mode: "no-cors", headers: {"Content-Type": "text/plain"}, body: "x"});
  document.querySelector("#ambiguous").onclick = () => send("/ambiguous", {method: "POST",
    headers: {"Content-Type": "application/json"}, body: '{"duplicate":1,"duplicate":2}'});
</script>"##;

fn page(path: &str) -> (&'static str, &'static str, Vec<u8>) {
    let (status, body): (&'static str, String) = match path {
        "/" => ("200 OK", HOME.to_owned()),
        "/long" => (
            "200 OK",
            r#"<!doctype html><link rel="icon" href="data:,"><title>Long</title>
               <button type="button">Keep reading</button><div style="height:4000px">tall</div>"#
                .to_owned(),
        ),
        "/short" => (
            "200 OK",
            r#"<!doctype html><link rel="icon" href="data:,"><title>Short</title><button type="button">Nothing more</button>"#
                .to_owned(),
        ),
        "/empty" => ("204 No Content", String::new()),
        _ => ("404 Not Found", "unmanaged".to_owned()),
    };
    (status, "text/html; charset=utf-8", body.into_bytes())
}

fn path_of(head: &str) -> &str {
    head.lines().next().unwrap().split_whitespace().nth(1).unwrap()
}

fn warnings_of(value: &Value) -> Vec<Value> {
    value["warnings"].as_array().cloned().unwrap_or_default()
}

fn codes(value: &Value) -> Vec<String> {
    warnings_of(value)
        .iter()
        .map(|warning| warning["code"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_mode_tells_the_agent_what_was_refused_exactly_once() {
    let posts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&posts);
    let site = Site::start(move |head, _| {
        if head.starts_with("POST ") {
            seen.lock().unwrap().push(head.lines().next().unwrap().to_owned());
            return ("200 OK", "text/plain", b"saved".to_vec());
        }
        page(path_of(head))
    });
    // A server that hangs up before it answers: the connection fails at the transport level.
    let hangup = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let hangup_origin = format!("http://{}", hangup.local_addr().unwrap());
    hangup.set_nonblocking(true).unwrap();
    let hangup_stop = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&hangup_stop);
    let hangup_worker = thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            match hangup.accept() {
                Ok((stream, _)) => drop(stream),
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });

    let directory = tempfile::tempdir().unwrap();
    let launch = descriptor(
        directory.path(),
        json!({"ADL_MCP_PERMISSIONS":json!({
            "allowLoopback":true,"browserOrigins":[site.origin, hangup_origin],"operationMode":"standard",
        }).to_string()}),
    );
    let mut client = Client::launch(&launch, directory.path());

    let opened = client.call("adl_open", json!({"url":format!("{}/", site.origin)}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();

    // What the page asked for between actions is reported by the first observation, once,
    // with the origin only.
    let first = client.call("adl_observe", json!({"session_id":session}));
    let assets = warnings_of(&first);
    assert_eq!(assets.len(), 1, "{first}");
    assert_eq!(assets[0]["code"], "origin_not_allowed");
    assert_eq!(assets[0]["origin"], "http://127.0.0.1:9");
    assert_eq!(assets[0]["resource_type"], "image");
    assert_eq!(assets[0]["method"], "GET");
    assert_eq!(assets[0]["count"], 1);
    assert!(!first.to_string().contains("do-not-report"), "{first}");
    let again = client.call("adl_observe", json!({"session_id":session}));
    assert!(again.get("warnings").is_none(), "{again}");
    assert_eq!(again["revision"], first["revision"]);

    // A blocked write during an action: the result flags it, and nothing is repeated afterwards.
    let click = client.action(&session, "Update local", "click");
    let clicked = client.call("adl_act", click);
    assert_eq!(clicked["ok"], true, "{clicked}");
    client.observe_text_until(&session, "refused");
    assert!(posts.lock().unwrap().is_empty());
    let mut reported = codes(&clicked);
    if reported.is_empty() {
        // The page's request reached the mediator after the action had returned: the next
        // observation reports it instead, exactly once.
        let late = client.call("adl_observe", json!({"session_id":session}));
        reported = codes(&late);
        assert!(!reported.is_empty(), "{late}");
    } else {
        assert_eq!(clicked["network_blocked"], true, "{clicked}");
        assert_eq!(clicked["write_blocked"], true, "{clicked}");
        assert!(!clicked.to_string().contains("do-not-report"));
    }
    assert!(
        reported
            .iter()
            .all(|code| matches!(code.as_str(), "method_requires_approval" | "background_write_blocked"
                | "contained_request_blocked" | "contained_action")),
        "{reported:?}"
    );
    assert!(reported.iter().any(|code| code.ends_with("_blocked") || code == "method_requires_approval"));
    let quiet = client.call("adl_observe", json!({"session_id":session}));
    assert!(quiet.get("warnings").is_none(), "{quiet}");

    // 204: there is nothing to load; the page stays, the session stays usable, and the result says so once.
    let current = client.call("adl_observe", json!({"session_id":session}));
    let empty = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":current["revision"],"url":format!("{}/empty", site.origin)}));
    assert_eq!(empty["ok"], true, "{empty}");
    assert_eq!(codes(&empty), ["no_content"], "{empty}");
    assert!(warnings_of(&empty)[0]["message"].as_str().unwrap().contains("204"));
    assert!(empty.get("network_blocked").is_none() && empty.get("write_blocked").is_none(), "{empty}");
    let kept = client.call("adl_observe", json!({"session_id":session}));
    assert_eq!(kept["ok"], true, "{kept}");
    assert!(kept.to_string().contains("Warnings fixture"), "{kept}");
    assert!(codes(&kept).iter().all(|code| code != "no_content"), "{kept}");

    // A page that fits the window cannot be scrolled; a page at its top cannot scroll up.
    let opened = client.call("adl_open", json!({"url":format!("{}/", site.origin)}));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    let current = client.call("adl_observe", json!({"session_id":session}));
    let moved = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":current["revision"],"url":format!("{}/short", site.origin)}));
    assert_eq!(moved["ok"], true, "{moved}");
    let scroll = |client: &mut Client, direction: &str| {
        let current = client.call("adl_observe", json!({"session_id":session}));
        client.call("adl_act", json!({"action":"scroll","session_id":session,
            "expected_revision":current["revision"],"direction":direction}))
    };
    let fits = scroll(&mut client, "down");
    assert_eq!(fits["error"]["code"], "E_UNSUPPORTED_ACTION", "{fits}");
    assert_eq!(fits["error"]["reason"], "not_scrollable", "{fits}");
    let current = client.call("adl_observe", json!({"session_id":session}));
    let moved = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":current["revision"],"url":format!("{}/long", site.origin)}));
    assert_eq!(moved["ok"], true, "{moved}");
    let edge = scroll(&mut client, "up");
    assert_eq!(edge["moved"], false, "{edge}");
    assert_eq!(edge["warnings"][0]["code"], "scroll_at_edge", "{edge}");
    assert!(edge["warnings"][0]["message"].as_str().unwrap().contains("top"));
    let down = scroll(&mut client, "down");
    assert_eq!(down["moved"], true, "{down}");
    assert!(down.get("warnings").is_none(), "{down}");

    // A site that hangs up: the failure keeps its code and names the reason, without the host.
    let hung = client.call("adl_open", json!({"url":format!("{hangup_origin}/")}));
    assert_eq!(hung["error"]["code"], "E_BACKEND_UNAVAILABLE", "{hung}");
    assert_eq!(hung["error"]["reason"], "transport_failure", "{hung}");
    assert!(!hung.to_string().contains("127.0.0.1"), "{hung}");
    assert!(posts.lock().unwrap().is_empty());
    hangup_stop.store(true, Ordering::Release);
    hangup_worker.join().unwrap();
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn an_unreachable_proxy_names_its_reason() {
    let site = Site::start(|head, _| page(path_of(head)));
    let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let dead = unused.local_addr().unwrap();
    drop(unused);
    let directory = tempfile::tempdir().unwrap();
    let launch = descriptor(
        directory.path(),
        json!({"ADL_NATIVE_BROWSER_JAVASCRIPT":"0",
            "ADL_MCP_RUNTIME_SETTINGS":json!({"browserProxyServer":format!("http://{dead}")}).to_string(),
            "ADL_MCP_PERMISSIONS":json!({
                "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"standard",
            }).to_string()}),
    );
    let mut client = Client::launch(&launch, directory.path());
    let opened = client.call("adl_open", json!({"url":format!("{}/", site.origin)}));
    assert_eq!(opened["error"]["code"], "E_BACKEND_UNAVAILABLE", "{opened}");
    assert_eq!(opened["error"]["reason"], "proxy_unreachable", "{opened}");
    assert!(!opened.to_string().contains(&dead.to_string()), "{opened}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_mode_names_why_a_write_cannot_wait_for_approval() {
    let posts = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&posts);
    let site = Site::start(move |head, body| {
        if head.starts_with("POST ") {
            seen.lock().unwrap().push((head.lines().next().unwrap().to_owned(), body.to_vec()));
            return ("200 OK", "text/plain", b"saved".to_vec());
        }
        page(path_of(head))
    });
    let token = "T".repeat(43);
    let authorization = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let broken = Arc::new(AtomicBool::new(false));
    let unavailable = Arc::clone(&broken);
    let entry = Arc::new(Mutex::new(Value::Null));
    let created = Arc::clone(&entry);
    let broker = Site::start(move |head, body| {
            assert!(head.to_ascii_lowercase().contains(&authorization));
            if unavailable.load(Ordering::Acquire) {
                return ("200 OK", "application/json", b"not an approval".to_vec());
            }
            let mut entry = created.lock().unwrap();
            if head.starts_with("POST /v1/requests ") {
                *entry = serde_json::from_slice(body).unwrap();
            }
            ("200 OK", "application/json", json!({
                "v":1,"request_id":entry["request_id"],"binding":entry["binding"],
                "expires_at":entry["expires_at"],"status":"pending","consumed_now":false,
            }).to_string().into_bytes())
    });

    let directory = tempfile::tempdir().unwrap();
    let launch = descriptor(
        directory.path(),
        json!({"ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":EPOCH,
            "ADL_MCP_PERMISSIONS":json!({
                "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask",
            }).to_string()}),
    );
    let mut client = Client::launch(&launch, directory.path());
    let open = |client: &mut Client| {
        let opened = client.call("adl_open", json!({"url":format!("{}/", site.origin)}));
        assert_eq!(opened["ok"], true, "{opened}");
        opened["session_id"].as_str().unwrap().to_owned()
    };

    // A write on another origin cannot be shown to a human: it is refused, and the action's result says so.
    let session = open(&mut client);
    let elsewhere = client.action(&session, "Update elsewhere", "click");
    let refused = client.call("adl_act", elsewhere);
    assert_eq!(refused["ok"], true, "{refused}");
    assert_eq!(refused["status"], "applied", "{refused}");
    let listed = warnings_of(&refused);
    let write = listed
        .iter()
        .find(|warning| warning["code"] == "request_not_approvable")
        .unwrap_or_else(|| panic!("no request_not_approvable warning: {refused}"));
    assert_eq!(write["origin"], "http://127.0.0.1:9");
    assert_eq!(write["method"], "POST");
    assert_eq!(refused["network_blocked"], true);
    assert_eq!(refused["write_blocked"], true);
    assert!(!refused.to_string().contains("do-not-report"), "{refused}");
    client.observe_text_until(&session, "refused");
    let quiet = client.call("adl_observe", json!({"session_id":session}));
    assert!(
        warnings_of(&quiet).iter().all(|warning| warning["code"] != "request_not_approvable"),
        "delivered twice: {quiet}"
    );

    // A body that cannot be described completely is not approvable either; the failure says why.
    let ambiguous = client.action(&session, "Check payload", "click");
    let failed = client.call("adl_act", ambiguous);
    assert_eq!(failed["error"]["code"], "E_ACTION_UNCERTAIN", "{failed}");
    assert_eq!(failed["error"]["reason"], "request_not_approvable", "{failed}");

    // The same click while its write waits is the same request; another action's write names the reason.
    let session = open(&mut client);
    let update = client.action(&session, "Update local", "click");
    let pending = client.call("adl_act", update);
    assert_eq!(pending["status"], "pending", "{pending}");
    let again = client.action(&session, "Update local", "click");
    let same = client.call("adl_act", again);
    assert_eq!(same["status"], "pending", "{same}");
    assert_eq!(same["request_id"], pending["request_id"], "{same}");
    let other = client.action(&session, "Check payload", "click");
    let blocked = client.call("adl_act", other);
    assert_eq!(blocked["status"], "applied", "{blocked}");
    assert_eq!(blocked["pending_request_id"], pending["request_id"], "{blocked}");
    assert_eq!(blocked["write_blocked"], true, "{blocked}");
    assert_eq!(blocked["warnings"][0]["code"], "approval_pending_other_action", "{blocked}");

    // An approval host that cannot register the request: the write is blocked and approval is unavailable.
    let session = open(&mut client);
    broken.store(true, Ordering::Release);
    let update = client.action(&session, "Update local", "click");
    let unavailable = client.call("adl_act", update);
    assert_eq!(unavailable["error"]["code"], "E_ACTION_UNCERTAIN", "{unavailable}");
    assert_eq!(unavailable["error"]["reason"], "approval_unavailable", "{unavailable}");
    assert!(posts.lock().unwrap().is_empty());
}
