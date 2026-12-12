//! The action and schema contract of `adl_act`: `include_diff`, `expected_target`, `click` on a link,
//! `target_replaced`, `save`, the optional fields of a failure, the document-bound `navigate`, the
//! tombstone of a denied approval and the size of `tools/list`.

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

fn path_of(head: &str) -> &str {
    head.lines().next().unwrap().split_whitespace().nth(1).unwrap()
}

fn html(body: &str) -> (&'static str, &'static str, Vec<u8>) {
    (
        "200 OK",
        "text/html; charset=utf-8",
        format!(r##"<!doctype html><link rel="icon" href="data:,"><title>Fixture</title>{body}"##).into_bytes(),
    )
}

fn standard(site: &Site, directory: &Path, mode: &str) -> Client {
    let launch = descriptor(
        directory,
        json!({"ADL_MCP_PERMISSIONS":json!({
            "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":mode,
        }).to_string()}),
    );
    Client::launch(&launch, directory)
}

fn open(client: &mut Client, origin: &str, path: &str) -> String {
    let opened = client.call("adl_open", json!({"url":format!("{origin}{path}")}));
    assert_eq!(opened["ok"], true, "{opened}");
    opened["session_id"].as_str().unwrap().to_owned()
}

fn element(live: &Value, name: &str) -> Value {
    live["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|element| element["name"] == name)
        .unwrap_or_else(|| panic!("no {name}: {live}"))
        .clone()
}

// ---- include_diff and expected_target (browser-settle, approval-retry, browser-action-freshness)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn include_diff_returns_the_page_reaction_and_expected_target_refuses_another_element() {
    let site = Site::start(|_, _| {
        html(
            r##"<button type="button" id="go">Go</button><button type="button" id="other">Other</button>
                <script>document.querySelector("#go").onclick = () => {
                  setTimeout(() => { document.querySelector("#go").textContent = "Went"; }, 40); };
                  document.querySelector("#other").onclick = () => { document.querySelector("#other").textContent = "Other changed"; };</script>"##,
        )
    });
    let directory = tempfile::tempdir().unwrap();
    let mut client = standard(&site, directory.path(), "standard");
    let session = open(&mut client, &site.origin, "/");

    // A mismatching expected_target refuses before anything is sent.
    let mut wrong = client.action(&session, "Go", "click");
    wrong["expected_target"] = json!({"role":"button","name":"Other"});
    let refused = client.call("adl_act", wrong);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "E_STALE_STATE", "{refused}");
    assert_eq!(refused["error"]["reason"], "expected_target_mismatch", "{refused}");
    let untouched = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
    assert_eq!(element(&untouched, "Go")["name"], "Go");
    // A malformed one is an invalid argument that names itself.
    let mut malformed = client.action(&session, "Go", "click");
    malformed["expected_target"] = json!({});
    let invalid = client.call("adl_act", malformed);
    assert_eq!(invalid["error"]["code"], "E_INVALID_ARGUMENT", "{invalid}");
    assert_eq!(invalid["error"]["argument"], "expected_target", "{invalid}");

    // A matching one passes; the diff carries what the page rendered after the click.
    let mut right = client.action(&session, "Go", "click");
    let issued = right["expected_revision"].clone();
    right["expected_target"] = json!({"role":"button","name":"Go"});
    right["include_diff"] = json!(true);
    let acted = client.call("adl_act", right);
    assert_eq!(acted["ok"], true, "{acted}");
    let diff = &acted["observation"];
    assert_eq!(diff["ok"], true, "{acted}");
    assert!(diff.to_string().contains("Went"), "the diff shows the page's reaction: {acted}");
    assert_eq!(acted["revision"], diff["revision"], "{acted}");
    assert!(acted["revision"].as_u64() > issued.as_u64());
    assert!(diff.to_string().len() < 7000, "the diff is bounded");
    // Browser input actions say what to do next.
    assert_eq!(acted["save"]["state"], "verification_required", "{acted}");
    assert_eq!(acted["save"]["next_step"], "observe");
    assert_eq!(acted["save"]["retry_action"], false);
}

// ---- failure shape (session-robustness, review-policy)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn failures_carry_the_argument_the_revision_and_the_setting_to_change() {
    let site = Site::start(|_, _| html(r##"<a href="/next">Next page</a><button type="button">Go</button>"##));
    let directory = tempfile::tempdir().unwrap();
    let mut client = standard(&site, directory.path(), "standard");
    let session = open(&mut client, &site.origin, "/");
    let live = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
    let current = live["revision"].as_u64().unwrap();

    let stale = client.call("adl_act", json!({"action":"read_state","session_id":session,"expected_revision":current + 5}));
    assert_eq!(stale["error"]["code"], "E_STALE_STATE", "{stale}");
    assert_eq!(stale["error"]["retryable"], true);
    assert_eq!(stale["error"]["revision"], current, "{stale}");
    for key in ["argument", "limit", "request_id", "workspace_setting", "policy_setting", "reason"] {
        assert!(stale["error"].get(key).is_none(), "{key}: {stale}");
    }

    let missing = client.call("adl_act", json!({"action":"read_state","session_id":session}));
    assert_eq!(missing["error"]["code"], "E_INVALID_ARGUMENT", "{missing}");
    assert_eq!(missing["error"]["argument"], "expected_revision", "{missing}");
    let unknown_action = client.call("adl_act", json!({"action":"fly","session_id":session,"expected_revision":current}));
    assert_eq!(unknown_action["error"]["argument"], "action", "{unknown_action}");

    // An address outside the session's origin names the setting that grants origins.
    let away = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":current,"url":"http://127.0.0.1:9/"}));
    assert_eq!(away["error"]["code"], "E_POLICY_DENIED", "{away}");
    assert_eq!(away["error"]["reason"], "origin_not_allowed", "{away}");
    assert_eq!(away["error"]["workspace_setting"], "agentdesklink.browserOrigins");
    assert!(away["error"]["policy_setting"].as_str().unwrap().contains("allowedOrigins"));
    assert!(!away.to_string().contains("127.0.0.1:9"), "no address is echoed");
}

// ---- click on a link (browser-navigation-mcp)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn click_on_a_link_follows_it_with_the_same_checks_where_clicking_is_not_granted() {
    let site = Site::start(|head, _| {
        html(if path_of(head) == "/next" {
            r##"<h1>Navigation complete</h1><button type="button">Destination button</button>"##
        } else {
            r##"<a id="next" href="/next">Next page</a><a href="http://127.0.0.1:9/away">Elsewhere</a>"##
        })
    });
    let directory = tempfile::tempdir().unwrap();
    let mut client = standard(&site, directory.path(), "read_only");
    let session = open(&mut client, &site.origin, "/");
    let live = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
    let link = element(&live, "Next page");
    assert!(link["actions"].to_string().contains("follow_link"), "{live}");

    // The expected target is checked as it is for any element.
    let wrong = client.call("adl_act", json!({"action":"click","session_id":session,"element_id":link["id"],
        "expected_revision":live["revision"],"expected_target":{"role":"button","name":"Next page"}}));
    assert_eq!(wrong["error"]["reason"], "expected_target_mismatch", "{wrong}");

    let clicked = client.call("adl_act", json!({"action":"click","session_id":session,"element_id":link["id"],
        "expected_revision":live["revision"],"expected_target":{"role":"link","name":"Next page"},"include_diff":true}));
    assert_eq!(clicked["ok"], true, "{clicked}");
    assert!(clicked["observation"].to_string().contains("Destination button"), "{clicked}");
    // The old element is gone with its document.
    let stale = client.call("adl_act", json!({"action":"click","session_id":session,"element_id":link["id"],
        "expected_revision":clicked["revision"]}));
    assert_eq!(stale["ok"], false, "{stale}");
    // A click on a control is still not granted.
    let after = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
    let button = element(&after, "Destination button");
    let denied = client.call("adl_act", json!({"action":"click","session_id":session,"element_id":button["id"],
        "expected_revision":after["revision"]}));
    assert_eq!(denied["ok"], false, "{denied}");
}

// ---- navigate is bound to the observed document (browser-action-freshness)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn navigate_and_back_fail_closed_when_the_document_changed_after_it_was_observed() {
    let site = Site::start(|head, _| match path_of(head) {
        "/next" => html(r##"<h1>Next</h1>"##),
        "/stable" => html(r##"<button type="button">Stable</button>"##),
        _ => html(
            r##"<button type="button">Anchor</button><script>
            setTimeout(() => { location.hash = "moved"; }, 5000);</script>"##,
        ),
    });
    let directory = tempfile::tempdir().unwrap();
    let mut client = standard(&site, directory.path(), "read_only");
    // Unchanged: navigating at the observed revision works.
    let session = open(&mut client, &site.origin, "/stable");
    let seen = client.call("adl_observe", json!({"session_id":session}));
    let revision = seen["revision"].as_u64().unwrap();
    let fine = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":revision,"url":format!("{}/next", site.origin)}));
    assert_eq!(fine["ok"], true, "{fine}");
    // After the navigation the new document is the one that counts, observed or not.
    let again = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":fine["revision"],"url":format!("{}/stable", site.origin)}));
    assert_eq!(again["ok"], true, "{again}");

    // A document observed, then moved on by the page itself (its address changed).
    let session = open(&mut client, &site.origin, "/");
    let seen = client.call("adl_observe", json!({"session_id":session}));
    assert_eq!(seen["ok"], true, "{seen}");
    let revision = seen["revision"].as_u64().unwrap();
    thread::sleep(Duration::from_millis(6000));
    let refused = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":revision,"url":format!("{}/next", site.origin)}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "E_STALE_STATE", "{refused}");
    assert_eq!(refused["error"]["reason"], "document_changed", "{refused}");
    assert_eq!(refused["error"]["revision"], revision, "{refused}");
    let back = client.call("adl_act", json!({"action":"back","session_id":session,"expected_revision":revision}));
    assert_eq!(back["error"]["reason"], "document_changed", "{back}");
}

// ---- target_replaced (session-robustness)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn a_checkbox_the_app_re_renders_succeeds_with_target_replaced_and_the_session_keeps_working() {
    let site = Site::start(|_, _| {
        html(
            r##"<input id="todo" type="checkbox" aria-label="Water plants"><input id="notes" aria-label="Notes">
            <script>document.getElementById("todo").addEventListener("input", () => {
              const old = document.getElementById("todo"), next = document.createElement("input");
              next.type = "checkbox"; next.id = "todo2"; next.checked = true; next.setAttribute("aria-label", "Water plants");
              old.replaceWith(next); });</script>"##,
        )
    });
    let directory = tempfile::tempdir().unwrap();
    let mut client = standard(&site, directory.path(), "standard");
    let session = open(&mut client, &site.origin, "/");
    let live = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
    let checkbox = element(&live, "Water plants");
    let checked = client.call("adl_act", json!({"action":"check","session_id":session,"element_id":checkbox["id"],
        "expected_revision":live["revision"],"checked":true}));
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(checked["warnings"][0]["code"], "target_replaced", "{checked}");
    assert!(checked.get("network_blocked").is_none() && checked.get("write_blocked").is_none());
    let after = client.call("adl_observe", json!({"session_id":session,"view":"semantic"}));
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(element(&after, "Water plants")["checked"], true, "{after}");
    let notes = element(&after, "Notes");
    let filled = client.call("adl_act", json!({"action":"fill","session_id":session,"element_id":notes["id"],
        "expected_revision":after["revision"],"value":"still works"}));
    assert_eq!(filled["ok"], true, "{filled}");
    assert_eq!(client.call("adl_sessions", json!({}))["sessions"].as_array().unwrap().len(), 1);
}

// ---- approval tombstone (approval-retry)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn a_denied_write_is_not_asked_again_but_a_different_one_may_be() {
    let posts = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&posts);
    let site = Site::start(move |head, body| {
        if head.starts_with("POST ") {
            received.lock().unwrap().push(format!("{} {}", path_of(head), String::from_utf8_lossy(body)));
            return ("200 OK", "text/plain", b"ok".to_vec());
        }
        html(
            r##"<button type="button" id="a">Update one</button><button type="button" id="b">Update two</button>
            <script>
            const post = body => fetch("/save", {method:"POST", headers:{"Content-Type":"application/json"}, body}).catch(() => {});
            document.querySelector("#a").onclick = () => post('{"n":1}');
            document.querySelector("#b").onclick = () => post('{"n":2}');
            </script>"##,
        )
    });
    let token = "T".repeat(43);
    let authorization = format!("authorization: bearer {}", token.to_ascii_lowercase());
    let decision = Arc::new(Mutex::new("pending"));
    let broker_decision = Arc::clone(&decision);
    let mut entry = Value::Null;
    let broker = Site::start(move |head, body| {
        assert!(head.to_ascii_lowercase().contains(&authorization));
        let request = head.lines().next().unwrap();
        let mut decision = broker_decision.lock().unwrap();
        if request.starts_with("POST /v1/requests ") {
            entry = serde_json::from_slice(body).unwrap();
            *decision = "pending";
        }
        let consume = request.starts_with("DELETE ") && *decision == "approved";
        if consume {
            *decision = "consumed";
        }
        (
            "200 OK",
            "application/json",
            json!({
                "v":1,"request_id":entry["request_id"],"binding":entry["binding"],
                "expires_at":entry["expires_at"],"status":*decision,"consumed_now":consume,
            })
            .to_string()
            .into_bytes(),
        )
    });
    let directory = tempfile::tempdir().unwrap();
    let launch = descriptor(
        directory.path(),
        json!({"ADL_APPROVAL_URL":broker.origin,"ADL_APPROVAL_TOKEN":token,"ADL_APPROVAL_EPOCH":EPOCH,
            "ADL_MCP_PERMISSIONS":json!({"allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"ask"}).to_string()}),
    );
    let mut client = Client::launch(&launch, directory.path());
    let session = open(&mut client, &site.origin, "/");

    let first = client.action(&session, "Update one", "click");
    let pending = client.call("adl_act", first);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["save"]["state"], "approval_pending", "{pending}");
    assert_eq!(pending["save"]["next_step"], "wait_for_approval");
    let denied_id = pending["request_id"].clone();

    let waiting = client.call("adl_approvals", json!({"session_id":session}));
    assert_eq!(waiting["status"], "pending", "{waiting}");
    *decision.lock().unwrap() = "denied";
    // The host's own poll may settle the denial first; the request id reads it either way.
    let until = Instant::now() + Duration::from_secs(8);
    let row = loop {
        let row = client.call("adl_approvals", json!({"request_id":denied_id}));
        if row["requests"][0]["status"] == "denied" {
            break row;
        }
        assert!(Instant::now() < until, "{row}");
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(row["requests"][0]["save"]["next_step"], "observe", "{row}");
    assert_eq!(row["requests"][0]["save"]["retry_action"], false, "{row}");

    // The same write, retried, is refused with the denied request's id and asks nobody.
    let retry = client.action(&session, "Update one", "click");
    let refused = client.call("adl_act", retry);
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["error"]["code"], "E_APPROVAL_DENIED", "{refused}");
    assert_eq!(refused["error"]["reason"], "approval_denied", "{refused}");
    assert_eq!(refused["error"]["request_id"], denied_id, "{refused}");
    assert_eq!(refused["error"]["retryable"], false);
    assert!(posts.lock().unwrap().is_empty(), "nothing was sent");

    // A different write opens a new request.
    let other = client.action(&session, "Update two", "click");
    let second = client.call("adl_act", other);
    assert_eq!(second["status"], "pending", "{second}");
    assert_ne!(second["request_id"], denied_id, "{second}");
    assert!(posts.lock().unwrap().is_empty());
}

// ---- tools/list (mcp.test.ts size guard)

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn tool_definitions_stay_small_and_keep_their_constraints() {
    let site = Site::start(|_, _| html("<p>x</p>"));
    let directory = tempfile::tempdir().unwrap();
    let mut client = standard(&site, directory.path(), "read_only");
    let tools = client.rpc("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap();
    let bytes = serde_json::to_string(tools).unwrap().len();
    assert!(bytes <= 9200, "tool definitions take {bytes} bytes (limit 9200)");
    let find = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap_or_else(|| panic!("{name}"));
    let open = &find("adl_open")["inputSchema"]["properties"];
    assert_eq!(open["mode"]["default"], "strict_isolated");
    assert_eq!(open["url"]["maxLength"], 2048);
    let observe = &find("adl_observe")["inputSchema"]["properties"];
    assert_eq!(observe["since_revision"]["minimum"], 1);
    assert!(observe["include"]["items"]["enum"].as_array().unwrap().iter().any(|field| field == "options_total"));
    let act = find("adl_act");
    for word in ["warnings", "reason", "save", "include_diff", "expected_target"] {
        assert!(act["description"].as_str().unwrap().contains(word), "{word}");
    }
    assert!(act["inputSchema"]["properties"]["include_diff"].is_object());
    assert!(find("adl_observe")["description"].as_str().unwrap().contains("warnings"));
    for tool in tools {
        assert!(tool["inputSchema"].get("additionalProperties").is_none(), "{}", tool["name"]);
    }
}
