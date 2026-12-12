//! Held page writes, held form submissions (by a click, by Enter in a field, by a script in the click
//! handler), GET form navigations and contained Delete controls over stdio, real Chromium.
//! The state machine and its crossings are described in src/engine/held_write.rs.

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
        Self::launch_with(&[OsStr::new("--managed"), descriptor.as_os_str()], directory, &[])
    }

    fn launch_with(args: &[&OsStr], directory: &Path, env: &[(&str, String)]) -> Self {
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
        for (key, value) in env {
            command.env(key, value);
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
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"held-write-test","version":"1"},"capabilities":{}}),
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

const HOME: &str = r##"<!doctype html><link rel="icon" href="data:,"><title>Held write fixture</title>
<button type="button" id="save">Save record</button>
<button type="button" id="other">Other step</button>
<label for="note">Note</label><input id="note" type="text">
<label for="done">Done</label><input id="done" type="checkbox">
<label for="size">Size</label><select id="size"><option value="s">Small</option><option value="l">Large</option></select>
<form method="post" action="/billing/save-form"><input type="hidden" name="title" value="t">
  <button name="op" value="go">Save form</button></form>
<form id="handled" method="post" action="/never"><button>Add item</button></form>
<ul><li id="milk">Milk <button type="button" id="local">Delete Buy milk</button></li></ul>
<button type="button" id="server">Delete on server</button>
<button type="button" id="read">Delete by read</button>
<button type="button" id="leave">Delete and leave</button>
<button type="button" id="later">Delete and leave later</button>
<button type="button" id="send">Delete and send</button>
<div role="dialog" aria-label="Delete this item?"><button type="button" id="ok">OK</button></div>
<button type="button" id="go">Go</button>
<button type="button" id="twice">Save twice</button>
<form id="getform" method="get" action="/search"><input type="hidden" name="q" value="a b"><button>Run search</button></form>
<form id="scripted" method="post" action="/billing/script-form"><input type="hidden" name="s" value="1">
  <button type="button" id="viaSubmit">Script save</button><button type="button" id="viaLater">Script later</button></form>
<p id="fires">fires:</p>
<p id="result">ready</p>
<script>
  const result = document.querySelector("#result");
  const fired = name => { document.querySelector("#fires").textContent += " " + name; };
  const send = (url, method, body) => fetch(url, {method, headers: body === undefined ? {} : {"Content-Type": "application/json"}, body})
    .then(() => { result.textContent = "sent " + url; }, () => { result.textContent = "refused " + url; });
  const on = (id, handler) => { document.querySelector(id).onclick = handler; };
  on("#save", () => { fired("save"); send("/billing/save", "POST", '{"note":"fixture"}'); });
  on("#other", () => { fired("other"); send("/other", "POST", '{}'); });
  document.querySelector("#note").addEventListener("input", event => { fired("note"); send("/billing/autosave", "POST", JSON.stringify({note: event.target.value})); });
  document.querySelector("#done").addEventListener("change", event => { fired("done"); send("/billing/done", "PATCH", JSON.stringify({done: event.target.checked})); });
  document.querySelector("#size").addEventListener("change", event => { fired("size"); send("/billing/size", "PUT", JSON.stringify({size: event.target.value})); });
  document.querySelector("#handled").addEventListener("submit", event => { event.preventDefault(); fired("handled"); });
  on("#local", () => { fired("local"); document.querySelector("#milk").remove(); });
  on("#server", () => { fired("server"); send("/items/1", "DELETE"); });
  on("#read", () => { fired("read"); send("/items/1/remove", "GET"); });
  on("#leave", () => { fired("leave"); location.href = "/gone"; });
  on("#later", () => { fired("later"); setTimeout(() => { location.href = "/left"; }, 900); });
  on("#send", () => { fired("send"); });
  on("#ok", () => { fired("ok"); });
  on("#go", () => { fired("go"); });
  on("#viaSubmit", () => { fired("viaSubmit"); document.querySelector("#scripted").submit(); });
  on("#viaLater", () => { fired("viaLater"); setTimeout(() => document.querySelector("#scripted").submit(), 0); });
  on("#twice", () => { fired("twice"); send("/billing/twice-a", "POST", '{"n":1}'); send("/billing/twice-b", "POST", '{"n":2}'); });
</script>"##;

/// A page of fields whose forms Enter can submit; a trusted-input session presses keys in them.
const KEYS: &str = r##"<!doctype html><link rel="icon" href="data:,"><title>Keys fixture</title>
<style>body{margin:0;display:flex;flex-wrap:wrap;align-items:flex-start;gap:2px 4px;font:10px sans-serif}
form{display:contents}p{margin:0;flex-basis:100%}input,button{font:10px sans-serif;padding:0 2px;margin:0;max-width:80px}</style>
<form method="post" action="/billing/enter-form"><label for="title">Title</label><input id="title" name="title" type="text" value="t">
  <button name="op" value="go">Save entry</button></form>
<form method="get" action="/search"><label for="q">Query</label><input id="q" name="q" type="text" value="a b">
  <button>Run search</button></form>
<form method="post" action="/billing/solo"><label for="solo">Solo field</label><input id="solo" name="solo" type="text"></form>
<form method="post" action="/billing/danger"><label for="dg">Danger field</label><input id="dg" name="dg" type="text">
  <button>Delete account</button></form>
<button type="button" data-focus="title">Focus title</button><button type="button" data-focus="q">Focus query</button>
<button type="button" data-focus="solo">Focus solo</button><button type="button" data-focus="dg">Focus danger</button>
<p id="fires">fires:</p>
<script>
  document.querySelectorAll("[data-focus]").forEach(button => { button.onclick = () => document.getElementById(button.dataset.focus).focus(); });
  document.querySelectorAll("input").forEach(input => input.addEventListener("keydown", event => { document.querySelector("#fires").textContent += " " + input.id + ":" + event.key; }));
</script>"##;

type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// The site: every request that is not the page itself is recorded with its body.
fn site() -> (Site, Requests) {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let site = Site::start(move |head, body| {
        let first = head.lines().next().unwrap().to_owned();
        if first.starts_with("GET / ") {
            return ("200 OK", "text/html; charset=utf-8", HOME.as_bytes().to_vec());
        }
        if first.starts_with("GET /keys ") {
            return ("200 OK", "text/html; charset=utf-8", KEYS.as_bytes().to_vec());
        }
        seen.lock().unwrap().push((first, body.to_vec()));
        ("200 OK", "text/plain", b"saved".to_vec())
    });
    (site, requests)
}

/// An approval host whose decision the test sets. It records every created request.
struct Approver {
    site: Site,
    decision: Arc<Mutex<&'static str>>,
    created: Arc<Mutex<Vec<Value>>>,
    token: String,
}

fn approver() -> Approver {
    let token = "T".repeat(43);
    let decision = Arc::new(Mutex::new("pending"));
    let created = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (state, list) = (Arc::clone(&decision), Arc::clone(&created));
    let site = Site::start(move |head, body| {
        let request = head.lines().next().unwrap().to_owned();
        let mut decision = state.lock().unwrap();
        let mut list = list.lock().unwrap();
        if request.starts_with("POST /v1/requests ") {
            list.push(serde_json::from_slice(body).unwrap());
            *decision = "pending";
        }
        let id = request.split_whitespace().nth(1).unwrap().rsplit('/').next().unwrap().to_owned();
        let entry = list
            .iter()
            .rev()
            .find(|entry| request.starts_with("POST ") || entry["request_id"] == id.as_str())
            .cloned()
            .unwrap_or(Value::Null);
        let consume = request.starts_with("DELETE ") && *decision == "approved";
        if consume {
            *decision = "consumed";
        }
        ("200 OK", "application/json", json!({
            "v":1,"request_id":entry["request_id"],"binding":entry["binding"],
            "expires_at":entry["expires_at"],"status":*decision,"consumed_now":consume,
        }).to_string().into_bytes())
    });
    Approver { site, decision, created, token }
}

impl Approver {
    fn set(&self, decision: &'static str) {
        *self.decision.lock().unwrap() = decision;
    }

    fn created(&self) -> usize {
        self.created.lock().unwrap().len()
    }

    fn last_summary(&self) -> Value {
        self.created.lock().unwrap().last().unwrap()["summary"].clone()
    }
}

fn launch(directory: &Path, site: &Site, approver: Option<&Approver>, permissions: Value) -> Client {
    let mut permissions = permissions;
    permissions["allowLoopback"] = json!(true);
    if permissions.get("browserOrigins").is_none() {
        permissions["browserOrigins"] = json!([site.origin]);
    }
    let mut env = json!({"ADL_MCP_PERMISSIONS":permissions.to_string()});
    if let Some(approver) = approver {
        env["ADL_APPROVAL_URL"] = json!(approver.site.origin);
        env["ADL_APPROVAL_TOKEN"] = json!(approver.token);
        env["ADL_APPROVAL_EPOCH"] = json!(EPOCH);
    }
    let launch = descriptor(directory, env);
    Client::launch(&launch, directory)
}

fn open(client: &mut Client, site: &Site) -> String {
    open_at(client, site, "/")
}

fn open_at(client: &mut Client, site: &Site, path: &str) -> String {
    let opened = client.call("adl_open", json!({"url":format!("{}{path}", site.origin)}));
    assert_eq!(opened["ok"], true, "{opened}");
    opened["session_id"].as_str().unwrap().to_owned()
}

/// A direct launch (`--config`) of the ask tier with keys: trusted input on the numeric loopback
/// site, an approval host, and form submission. The only configuration that has both holding and keys.
fn launch_with_keys(directory: &Path, site: &Site, approver: &Approver) -> Client {
    let config = directory.canonicalize().unwrap().join("keys.json");
    std::fs::write(
        &config,
        json!({"allowLoopback":true,"browserOrigins":[site.origin],"browserExecutable":chromium(),
            "browserJavaScript":true,"allowBrowserDomActions":true,"allowBrowserTrustedClick":true,
            "allowFormSubmission":true})
        .to_string(),
    )
    .unwrap();
    Client::launch_with(
        &[OsStr::new("--config"), config.as_os_str()],
        directory,
        &[
            ("ADL_APPROVAL_URL", approver.site.origin.clone()),
            ("ADL_APPROVAL_TOKEN", approver.token.clone()),
            ("ADL_APPROVAL_EPOCH", EPOCH.to_owned()),
        ],
    )
}

fn act(client: &mut Client, session: &str, name: &str, action: &str, extra: Value) -> Value {
    let mut request = client.action(session, name, action);
    for (key, value) in extra.as_object().unwrap() {
        request[key] = value.clone();
    }
    client.call("adl_act", request)
}

fn click(client: &mut Client, session: &str, name: &str) -> Value {
    act(client, session, name, "click", json!({}))
}

fn commit(client: &mut Client, session: &str, request: &Value) -> Value {
    let live = client.call("adl_observe", json!({"session_id":session}));
    client.call("adl_act", json!({"action":"commit","session_id":session,
        "confirmation_id":request,"expected_revision":live["revision"]}))
}

fn page_text(client: &mut Client, session: &str) -> String {
    client.call("adl_observe", json!({"session_id":session})).to_string()
}

fn fires(client: &mut Client, session: &str) -> String {
    let text = page_text(client, session);
    let start = text.find("fires:").unwrap_or_else(|| panic!("no fire log: {text}"));
    let rest = &text[start..];
    rest[..rest.find(['"', '\\']).unwrap_or(rest.len())].trim().to_owned()
}

fn status_of(client: &mut Client, session: &str, request: &Value) -> Value {
    client.call("adl_approvals", json!({"request_id":request,"session_id":session}))["requests"][0]["status"].clone()
}

fn firsts(requests: &Requests) -> Vec<String> {
    requests.lock().unwrap().iter().map(|(first, _)| first.clone()).collect()
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_a_held_write_survives_the_same_and_other_actions_and_ends_with_every_exit() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    // The fixture saves under a payment-like path, so no site grant is offered and nothing polls
    // the approval host in the background: every decision reaches the engine through a tool call.
    let mut client = launch(directory.path(), &site, Some(&approver), json!({"operationMode":"ask"}));
    let session = open(&mut client, &site);

    // Held: nothing left, one request was made.
    let first = click(&mut client, &session, "Save record");
    assert_eq!(first["status"], "pending", "{first}");
    assert_eq!(approver.last_summary()["target"], "POST /billing/save");
    assert!(requests.lock().unwrap().is_empty());

    // Re-click x pending: the same request, no dispatch, no second request.
    for _ in 0..2 {
        let again = click(&mut client, &session, "Save record");
        assert_eq!(again["status"], "pending", "{again}");
        assert_eq!(again["request_id"], first["request_id"]);
        assert_eq!(again["already_pending"], true);
    }
    assert_eq!(fires(&mut client, &session), "fires: save");
    assert_eq!(approver.created(), 1);

    // Another action x pending: it runs, its own write is refused and named, the hold stays.
    let other = click(&mut client, &session, "Other step");
    assert_eq!(other["status"], "applied", "{other}");
    assert_eq!(other["pending_request_id"], first["request_id"]);
    assert_eq!(other["write_blocked"], true, "{other}");
    assert_eq!(other["warnings"][0]["code"], "approval_pending_other_action", "{other}");
    assert_eq!(other["save"], json!({"state":"draft_unsaved","next_step":"wait_for_approval","retry_action":false}), "{other}");
    client.observe_text_until(&session, "refused /other");
    let filled = act(&mut client, &session, "Note", "fill", json!({"value":"beside"}));
    assert_eq!(filled["status"], "applied", "{filled}");
    assert_eq!(filled["pending_request_id"], first["request_id"]);
    // A submit button is not dispatched beside a held write.
    let form = click(&mut client, &session, "Save form");
    assert!(form.get("error").is_some(), "{form}");
    assert_eq!(status_of(&mut client, &session, &first["request_id"]), "pending");
    assert_eq!(approver.created(), 1);
    assert!(requests.lock().unwrap().is_empty());

    // Approve x commit: sent exactly once; a second commit finds nothing.
    approver.set("approved");
    let sent = commit(&mut client, &session, &first["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200);
    let replay = commit(&mut client, &session, &first["request_id"]);
    assert_eq!(replay["error"]["code"], "E_STALE_STATE", "{replay}");
    assert_eq!(*requests.lock().unwrap(), [(
        "POST /billing/save HTTP/1.1".to_owned(), br#"{"note":"fixture"}"#.to_vec(),
    )]);
    client.observe_text_until(&session, "sent /billing/save");

    // Expiry x commit: an expired approval sends nothing, even if the commit arrives.
    let second = click(&mut client, &session, "Save record");
    assert_eq!(second["status"], "pending", "{second}");
    assert_ne!(second["request_id"], first["request_id"]);
    approver.set("expired");
    let expired = commit(&mut client, &session, &second["request_id"]);
    assert!(expired.get("error").is_some(), "{expired}");
    client.observe_text_until(&session, "refused /billing/save");
    approver.set("approved");
    let after = commit(&mut client, &session, &second["request_id"]);
    assert_eq!(after["error"]["code"], "E_STALE_STATE", "{after}");

    // Navigation x pending: the hold is withdrawn; a later approval sends nothing.
    let third = click(&mut client, &session, "Save record");
    assert_eq!(third["status"], "pending", "{third}");
    assert_ne!(third["request_id"], second["request_id"]);
    let live = client.call("adl_observe", json!({"session_id":session}));
    let moved = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "url":format!("{}/", site.origin),"expected_revision":live["revision"]}));
    assert_eq!(moved["ok"], true, "{moved}");
    approver.set("approved");
    let gone = commit(&mut client, &session, &third["request_id"]);
    assert_eq!(gone["error"]["code"], "E_STALE_STATE", "{gone}");
    assert_eq!(status_of(&mut client, &session, &third["request_id"]), "invalidated");

    // Re-click x deny: the denial ends the hold without a dispatch.
    let fourth = click(&mut client, &session, "Save record");
    assert_eq!(fourth["status"], "pending", "{fourth}");
    let dispatched = fires(&mut client, &session);
    approver.set("denied");
    let denied = click(&mut client, &session, "Save record");
    assert_eq!(denied["error"]["code"], "E_APPROVAL_DENIED", "{denied}");
    assert_eq!(fires(&mut client, &session), dispatched, "a denial is never dispatched again");
    client.observe_text_until(&session, "refused /billing/save");
    let late = commit(&mut client, &session, &fourth["request_id"]);
    assert_eq!(late["error"]["code"], "E_STALE_STATE", "{late}");
    // Deny x the same write again: the denial stands for these exact bytes in this session. The
    // click runs, its write is refused and nobody is asked a second time.
    let asked = approver.created();
    let again = click(&mut client, &session, "Save record");
    assert_eq!(again["error"]["code"], "E_APPROVAL_DENIED", "{again}");
    assert_eq!(again["error"]["reason"], "approval_denied", "{again}");
    assert_eq!(again["error"]["request_id"], fourth["request_id"], "{again}");
    assert_eq!(approver.created(), asked);
    assert_eq!(fires(&mut client, &session), format!("{dispatched} save"));
    client.observe_text_until(&session, "refused /billing/save");
    assert_eq!(client.call("adl_close", json!({"session_id":session}))["closed"], true);

    // A denial belongs to its session: another session asks anew.
    let session = open(&mut client, &site);
    // Session close x pending: the hold is withdrawn with the session.
    let fifth = click(&mut client, &session, "Save record");
    assert_eq!(fifth["status"], "pending", "{fifth}");
    assert_eq!(client.call("adl_close", json!({"session_id":session}))["closed"], true);
    approver.set("approved");
    let closed = client.call("adl_act", json!({"action":"commit","session_id":session,
        "confirmation_id":fifth["request_id"],"expected_revision":fifth["revision"]}));
    assert_eq!(closed["error"]["code"], "E_TARGET_NOT_FOUND", "{closed}");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(firsts(&requests), ["POST /billing/save HTTP/1.1"]);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_fill_check_select_and_form_writes_are_held_and_a_cancelled_task_sends_nothing() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, Some(&approver), json!({"operationMode":"ask"}));
    let session = open(&mut client, &site);

    // Fill: held with its exact content, sent once after approval.
    let filled = act(&mut client, &session, "Note", "fill", json!({"value":"milk"}));
    assert_eq!(filled["status"], "pending", "{filled}");
    let summary = approver.last_summary();
    assert_eq!(summary["target"], "POST /billing/autosave");
    assert_eq!(summary["details"][0], r#"Body (application/json): {"note":"milk"}"#);
    assert!(requests.lock().unwrap().is_empty());
    // The same fill again is the same request; a fill with another value is another action.
    let again = act(&mut client, &session, "Note", "fill", json!({"value":"milk"}));
    assert_eq!(again["request_id"], filled["request_id"], "{again}");
    assert_eq!(approver.created(), 1);
    approver.set("approved");
    let sent = commit(&mut client, &session, &filled["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");

    // Check: held; a denial sends nothing.
    let checked = act(&mut client, &session, "Done", "check", json!({"checked":true}));
    assert_eq!(checked["status"], "pending", "{checked}");
    assert_eq!(approver.last_summary()["target"], "PATCH /billing/done");
    approver.set("denied");
    let denied = commit(&mut client, &session, &checked["request_id"]);
    assert_eq!(denied["error"]["code"], "E_APPROVAL_DENIED", "{denied}");
    client.observe_text_until(&session, "refused /billing/done");

    // Select: held and sent.
    let selected = act(&mut client, &session, "Size", "select", json!({"value":"Large"}));
    assert_eq!(selected["status"], "pending", "{selected}");
    assert_eq!(approver.last_summary()["target"], "PUT /billing/size");
    approver.set("approved");
    assert_eq!(commit(&mut client, &session, &selected["request_id"])["status"], "sent");

    // A form the page handles itself is an ordinary click.
    let handled = click(&mut client, &session, "Add item");
    assert_eq!(handled["status"], "applied", "{handled}");
    assert!(fires(&mut client, &session).ends_with("handled"));
    let before = approver.created();

    // A real submission is held with the fields the browser encoded, and the document stays.
    let form = click(&mut client, &session, "Save form");
    assert_eq!(form["status"], "pending", "{form}");
    assert_eq!(approver.created(), before + 1);
    let summary = approver.last_summary();
    assert_eq!(summary["action"], "send_request");
    assert_eq!(summary["target"], "POST /billing/save-form");
    assert_eq!(summary["details"], json!([
        "Body (application/x-www-form-urlencoded)",
        r#"Field "title" = "t""#,
        r#"Field "op" = "go""#,
    ]));
    assert_eq!(firsts(&requests).len(), 2);
    let same = click(&mut client, &session, "Save form");
    assert_eq!(same["request_id"], form["request_id"], "{same}");
    approver.set("approved");
    let sent = commit(&mut client, &session, &form["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200);
    assert!(page_text(&mut client, &session).contains("Held write fixture"));

    // Cancel x approve: a task that was cancelled while its write waited sends nothing afterwards.
    let step = client.action(&session, "Note", "fill");
    let mut step = step;
    step["value"] = json!("cancelled");
    let submitted = client.call("adl_execute", json!({
        "expected_revisions":{(session.as_str()):step["expected_revision"]},
        "steps":[step,{"action":"read_state","session_id":session}],
    }));
    assert_eq!(submitted["ok"], true, "{submitted}");
    let until = Instant::now() + Duration::from_secs(8);
    let task = loop {
        let task = client.call("adl_task", json!({"task_id":submitted["task_id"]}));
        if matches!(task["status"].as_str(), Some("blocked_on_approval" | "failed")) {
            break task;
        }
        assert!(Instant::now() < until, "{task}");
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(task["status"], "blocked_on_approval", "{task}");
    let cancelled = client.call("adl_task", json!({"task_id":task["task_id"],"command":"cancel"}));
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    approver.set("approved");
    let prohibited = commit(&mut client, &session, &task["pending_request_id"]);
    assert!(matches!(prohibited["error"]["code"].as_str(), Some("E_CANCELLED" | "E_STALE_STATE")), "{prohibited}");
    thread::sleep(Duration::from_millis(300));

    assert_eq!(*requests.lock().unwrap(), [
        ("POST /billing/autosave HTTP/1.1".to_owned(), br#"{"note":"milk"}"#.to_vec()),
        ("PUT /billing/size HTTP/1.1".to_owned(), br#"{"size":"l"}"#.to_vec()),
        ("POST /billing/save-form HTTP/1.1".to_owned(), b"title=t&op=go".to_vec()),
    ]);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn all_operations_sends_the_one_write_of_a_click_fill_check_select_or_form_at_once() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, Some(&approver),
        json!({"operationMode":"standard","allowAllOperations":true}));
    let session = open(&mut client, &site);

    for (name, action, extra) in [
        ("Save record", "click", json!({})),
        ("Note", "fill", json!({"value":"milk"})),
        ("Done", "check", json!({"checked":true})),
        ("Size", "select", json!({"value":"Large"})),
        ("Save form", "click", json!({})),
    ] {
        let sent = act(&mut client, &session, name, action, extra);
        assert_eq!(sent["status"], "sent", "{name}: {sent}");
        assert_eq!(sent["result"]["http_status"], 200, "{name}");
        assert!(sent.get("request_id").is_none(), "{name}: {sent}");
    }
    assert_eq!(approver.created(), 0, "nobody is asked in this tier");
    assert_eq!(*requests.lock().unwrap(), [
        ("POST /billing/save HTTP/1.1".to_owned(), br#"{"note":"fixture"}"#.to_vec()),
        ("POST /billing/autosave HTTP/1.1".to_owned(), br#"{"note":"milk"}"#.to_vec()),
        ("PATCH /billing/done HTTP/1.1".to_owned(), br#"{"done":true}"#.to_vec()),
        ("PUT /billing/size HTTP/1.1".to_owned(), br#"{"size":"l"}"#.to_vec()),
        ("POST /billing/save-form HTTP/1.1".to_owned(), b"title=t&op=go".to_vec()),
    ]);
    // An ordinary click that sends nothing is still just applied.
    let plain = click(&mut client, &session, "Go");
    assert_eq!(plain["status"], "applied", "{plain}");
    // The grant covers an action's one write. An action that sends two is not approvable in any
    // tier: neither write leaves, and the result says so.
    let before = firsts(&requests).len();
    let twice = click(&mut client, &session, "Save twice");
    assert_eq!(twice["status"], "applied", "{twice}");
    assert_eq!(twice["write_blocked"], true, "{twice}");
    assert!(has_code(&twice, "request_not_approvable"), "{twice}");
    thread::sleep(Duration::from_millis(500));
    let seen = firsts(&requests);
    assert_eq!(seen.len(), before, "{seen:?}");
    assert_eq!(approver.created(), 0);
}

fn has_code(value: &Value, code: &str) -> bool {
    warnings_of(value).iter().any(|warning| warning["code"] == code)
}

fn warnings_of(value: &Value) -> Vec<Value> {
    value["warnings"].as_array().cloned().unwrap_or_default()
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_a_delete_runs_contained_and_says_what_it_needed() {
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, None, json!({"operationMode":"standard"}));
    let session = open(&mut client, &site);

    // A Delete that stays in the page runs, says it was contained, and the session goes on.
    let local = click(&mut client, &session, "Delete Buy milk");
    assert_eq!(local["status"], "applied", "{local}");
    assert_eq!(local["contained"], true);
    assert!(has_code(&local, "contained_action"), "{local}");
    assert!(local.get("blocked_reason").is_none(), "{local}");
    assert!(!page_text(&mut client, &session).contains("Delete Buy milk"));
    // The confirm button of a Delete dialog is contained the same way.
    let confirm = click(&mut client, &session, "OK");
    assert_eq!(confirm["contained"], true, "{confirm}");

    // A Delete that needs the server is stopped before its request leaves, and the result says why.
    for (name, reason, flag) in [
        ("Delete on server", "requires_ask_mode", "write_blocked"),
        ("Delete by read", "contained_request_blocked", "network_blocked"),
        ("Delete and leave", "contained_request_blocked", "network_blocked"),
    ] {
        let stopped = click(&mut client, &session, name);
        assert_eq!(stopped["status"], "applied", "{name}: {stopped}");
        assert_eq!(stopped["contained"], true, "{name}");
        assert_eq!(stopped["blocked_reason"], reason, "{name}: {stopped}");
        assert_eq!(stopped[flag], true, "{name}: {stopped}");
        assert!(has_code(&stopped, "contained_action"), "{name}");
        // The page stays and the session goes on.
        assert!(page_text(&mut client, &session).contains("Held write fixture"), "{name}");
    }
    assert_eq!(fires(&mut client, &session), "fires: local ok server read leave");

    // A navigation that starts after the action returned is stopped and shows in an observation.
    let later = click(&mut client, &session, "Delete and leave later");
    assert_eq!(later["contained"], true, "{later}");
    assert!(later.get("blocked_reason").is_none(), "{later}");
    let until = Instant::now() + Duration::from_secs(6);
    loop {
        let seen = client.call("adl_observe", json!({"session_id":session}));
        assert!(seen.to_string().contains("Held write fixture"), "{seen}");
        if has_code(&seen, "contained_request_blocked") {
            break;
        }
        assert!(Instant::now() < until, "the late navigation was not reported");
        thread::sleep(Duration::from_millis(100));
    }

    // A control that is consequential for another reason stays refused before dispatch.
    let gated = click(&mut client, &session, "Delete and send");
    assert!(gated.get("error").is_some(), "{gated}");
    assert!(!fires(&mut client, &session).contains("send"));
    // An ordinary control is not contained.
    let ordinary = click(&mut client, &session, "Go");
    assert_eq!(ordinary["status"], "applied", "{ordinary}");
    assert!(ordinary.get("contained").is_none(), "{ordinary}");
    assert!(requests.lock().unwrap().is_empty(), "{:?}", firsts(&requests));
    drop(client);

    // The deny list keeps Delete gated before dispatch.
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, None,
        json!({"operationMode":"standard","consequentialDenyLabels":["Delete"]}));
    let session = open(&mut client, &site);
    let denied = click(&mut client, &session, "Delete Buy milk");
    assert!(denied.get("error").is_some(), "{denied}");
    assert_eq!(fires(&mut client, &session), "fires:");
    drop(client);

    // The allow list needs no containment.
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, None,
        json!({"operationMode":"standard","consequentialAllowLabels":["Delete"]}));
    let session = open(&mut client, &site);
    let allowed = click(&mut client, &session, "Delete Buy milk");
    assert_eq!(allowed["status"], "applied", "{allowed}");
    assert!(allowed.get("contained").is_none(), "{allowed}");
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_a_contained_delete_asks_only_for_the_write_it_sends() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, Some(&approver), json!({"operationMode":"ask"}));
    let session = open(&mut client, &site);

    // A local Delete runs without a dialog.
    let local = click(&mut client, &session, "Delete Buy milk");
    assert_eq!(local["status"], "applied", "{local}");
    assert_eq!(local["contained"], true);
    assert_eq!(approver.created(), 0);
    // A Delete that reads is stopped and says so.
    let read = click(&mut client, &session, "Delete by read");
    assert_eq!(read["blocked_reason"], "contained_request_blocked", "{read}");
    // A Delete that is gated for another reason is not dispatched.
    let gated = click(&mut client, &session, "Delete and send");
    assert!(gated.get("error").is_some(), "{gated}");
    assert_eq!(fires(&mut client, &session), "fires: local read");

    // A Delete that writes is held with its exact request, and sent only after approval.
    let server = click(&mut client, &session, "Delete on server");
    assert_eq!(server["status"], "pending", "{server}");
    assert_eq!(server["contained"], true);
    assert_eq!(approver.created(), 1);
    assert_eq!(approver.last_summary()["target"], "DELETE /items/1");
    assert!(requests.lock().unwrap().is_empty());
    approver.set("approved");
    let sent = commit(&mut client, &session, &server["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(firsts(&requests), ["DELETE /items/1 HTTP/1.1"]);
}

fn focus(client: &mut Client, session: &str, name: &str) {
    let focused = click(client, session, name);
    assert_eq!(focused["status"], "applied", "{name}: {focused}");
}

fn enter(client: &mut Client, session: &str, name: &str) -> Value {
    act(client, session, name, "press", json!({"value":"Enter"}))
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_enter_in_a_field_is_held_like_a_click_and_meets_every_exit() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch_with_keys(directory.path(), &site, &approver);
    let session = open_at(&mut client, &site, "/keys");

    // Held: the browser's own encoding of the form, with the default button's name and value.
    focus(&mut client, &session, "Focus title");
    let first = enter(&mut client, &session, "Title");
    assert_eq!(first["status"], "pending", "{first}");
    let summary = approver.last_summary();
    assert_eq!(summary["target"], "POST /billing/enter-form");
    assert_eq!(summary["details"], json!([
        "Body (application/x-www-form-urlencoded)",
        r#"Field "title" = "t""#,
        r#"Field "op" = "go""#,
    ]));
    assert!(requests.lock().unwrap().is_empty());

    // Re-press x pending: the same request, no key, no second request.
    for _ in 0..2 {
        let again = enter(&mut client, &session, "Title");
        assert_eq!(again["status"], "pending", "{again}");
        assert_eq!(again["request_id"], first["request_id"]);
        assert_eq!(again["already_pending"], true);
    }
    assert_eq!(approver.created(), 1);
    assert_eq!(fires(&mut client, &session), "fires: title:Enter");

    // Another action x pending: it runs and names the request; Enter in another field is refused
    // before any key; the hold stays.
    let other = click(&mut client, &session, "Focus query");
    assert_eq!(other["status"], "applied", "{other}");
    assert_eq!(other["pending_request_id"], first["request_id"], "{other}");
    let beside = enter(&mut client, &session, "Query");
    assert!(beside.get("error").is_some(), "{beside}");
    assert_eq!(fires(&mut client, &session), "fires: title:Enter");
    assert_eq!(status_of(&mut client, &session, &first["request_id"]), "pending");
    assert_eq!(approver.created(), 1);

    // Approve x commit: sent once, as the browser encoded it; a second commit finds nothing.
    approver.set("approved");
    let sent = commit(&mut client, &session, &first["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200);
    let replay = commit(&mut client, &session, &first["request_id"]);
    assert_eq!(replay["error"]["code"], "E_STALE_STATE", "{replay}");
    assert_eq!(*requests.lock().unwrap(), [(
        "POST /billing/enter-form HTTP/1.1".to_owned(), b"title=t&op=go".to_vec(),
    )]);

    // Re-press x deny: the denial ends the hold without a key; the same write again is not asked again.
    focus(&mut client, &session, "Focus title");
    let second = enter(&mut client, &session, "Title");
    assert_eq!(second["status"], "pending", "{second}");
    assert_ne!(second["request_id"], first["request_id"]);
    approver.set("denied");
    let denied = enter(&mut client, &session, "Title");
    assert_eq!(denied["error"]["code"], "E_APPROVAL_DENIED", "{denied}");
    assert_eq!(fires(&mut client, &session), "fires: title:Enter title:Enter");
    let asked = approver.created();
    let again = enter(&mut client, &session, "Title");
    assert_eq!(again["error"]["code"], "E_APPROVAL_DENIED", "{again}");
    assert_eq!(again["error"]["reason"], "approval_denied", "{again}");
    assert_eq!(again["error"]["request_id"], second["request_id"], "{again}");
    assert_eq!(approver.created(), asked);
    assert_eq!(requests.lock().unwrap().len(), 1);

    // Navigation x pending: the hold is withdrawn; a late approval sends nothing.
    let session = {
        client.call("adl_close", json!({"session_id":session}));
        open_at(&mut client, &site, "/keys")
    };
    focus(&mut client, &session, "Focus title");
    let third = enter(&mut client, &session, "Title");
    assert_eq!(third["status"], "pending", "{third}");
    let live = client.call("adl_observe", json!({"session_id":session}));
    let moved = client.call("adl_act", json!({"action":"navigate","session_id":session,
        "url":format!("{}/keys", site.origin),"expected_revision":live["revision"]}));
    assert_eq!(moved["ok"], true, "{moved}");
    approver.set("approved");
    let gone = commit(&mut client, &session, &third["request_id"]);
    assert_eq!(gone["error"]["code"], "E_STALE_STATE", "{gone}");
    assert_eq!(status_of(&mut client, &session, &third["request_id"]), "invalidated");

    // Cancel x approve: a task that was cancelled while its press waited sends nothing afterwards.
    focus(&mut client, &session, "Focus title");
    let mut step = client.action(&session, "Title", "press");
    step["value"] = json!("Enter");
    let submitted = client.call("adl_execute", json!({
        "expected_revisions":{(session.as_str()):step["expected_revision"]},
        "steps":[step,{"action":"read_state","session_id":session}],
    }));
    assert_eq!(submitted["ok"], true, "{submitted}");
    let until = Instant::now() + Duration::from_secs(10);
    let task = loop {
        let task = client.call("adl_task", json!({"task_id":submitted["task_id"]}));
        if matches!(task["status"].as_str(), Some("blocked_on_approval" | "failed")) {
            break task;
        }
        assert!(Instant::now() < until, "{task}");
        thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(task["status"], "blocked_on_approval", "{task}");
    let cancelled = client.call("adl_task", json!({"task_id":task["task_id"],"command":"cancel"}));
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    approver.set("approved");
    let prohibited = commit(&mut client, &session, &task["pending_request_id"]);
    assert!(matches!(prohibited["error"]["code"].as_str(), Some("E_CANCELLED" | "E_STALE_STATE")), "{prohibited}");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(requests.lock().unwrap().len(), 1, "{:?}", firsts(&requests));

    // A form with no default button: no key reaches the page.
    let keys_before = fires(&mut client, &session);
    focus(&mut client, &session, "Focus solo");
    let solo = enter(&mut client, &session, "Solo field");
    assert!(solo.get("error").is_some(), "{solo}");
    assert_eq!(fires(&mut client, &session), keys_before);

    // The default button is judged like a click on it: a Delete button of the form is asked about
    // in this tier (and a denial ends the hold like any other).
    focus(&mut client, &session, "Focus danger");
    let danger = enter(&mut client, &session, "Danger field");
    assert_eq!(danger["status"], "pending", "{danger}");
    assert_eq!(approver.last_summary()["target"], "POST /billing/danger");
    approver.set("denied");
    let refused = enter(&mut client, &session, "Danger field");
    assert_eq!(refused["error"]["code"], "E_APPROVAL_DENIED", "{refused}");
    assert_eq!(requests.lock().unwrap().len(), 1, "{:?}", firsts(&requests));

    // A GET form is a navigation, not a write: nobody is asked, the session goes to the result.
    let asked = approver.created();
    focus(&mut client, &session, "Focus query");
    let search = enter(&mut client, &session, "Query");
    assert_eq!(search["status"], "applied", "{search}");
    assert_eq!(search["navigated"], true, "{search}");
    assert_eq!(approver.created(), asked);
    assert_eq!(requests.lock().unwrap().last().unwrap().0, "GET /search?q=a+b HTTP/1.1");
    assert!(page_text(&mut client, &session).contains("saved"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_a_scripted_submission_is_held_when_proved_and_a_get_form_is_a_navigation() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, Some(&approver), json!({"operationMode":"ask"}));
    let session = open(&mut client, &site);

    // form.submit() in the click handler of the form's button: held with the browser's bytes.
    let held = click(&mut client, &session, "Script save");
    assert_eq!(held["status"], "pending", "{held}");
    assert_eq!(approver.last_summary()["target"], "POST /billing/script-form");
    assert!(requests.lock().unwrap().is_empty());
    let same = click(&mut client, &session, "Script save");
    assert_eq!(same["request_id"], held["request_id"], "{same}");
    approver.set("approved");
    let sent = commit(&mut client, &session, &held["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(*requests.lock().unwrap(), [(
        "POST /billing/script-form HTTP/1.1".to_owned(), b"s=1".to_vec(),
    )]);

    // A timer's submission after the click is not the click's: refused, nobody is asked.
    let asked = approver.created();
    let later = click(&mut client, &session, "Script later");
    assert_eq!(later["status"], "applied", "{later}");
    assert!(has_code(&later, "request_not_approvable"), "{later}");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(approver.created(), asked);
    assert_eq!(requests.lock().unwrap().len(), 1, "{:?}", firsts(&requests));

    // A GET form is a navigation: nobody is asked, and the session goes to the result.
    let search = click(&mut client, &session, "Run search");
    assert_eq!(search["status"], "applied", "{search}");
    assert_eq!(search["navigated"], true, "{search}");
    assert_eq!(approver.created(), asked);
    assert_eq!(requests.lock().unwrap().last().unwrap().0, "GET /search?q=a+b HTTP/1.1");
    assert!(page_text(&mut client, &session).contains("saved"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn all_operations_sends_a_proved_scripted_submission_at_once_and_runs_a_get_form_as_a_navigation() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(directory.path(), &site, Some(&approver),
        json!({"operationMode":"standard","allowAllOperations":true}));
    let session = open(&mut client, &site);

    let sent = click(&mut client, &session, "Script save");
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200);
    assert_eq!(*requests.lock().unwrap(), [(
        "POST /billing/script-form HTTP/1.1".to_owned(), b"s=1".to_vec(),
    )]);
    let later = click(&mut client, &session, "Script later");
    assert_eq!(later["status"], "applied", "{later}");
    assert!(has_code(&later, "request_not_approvable"), "{later}");
    thread::sleep(Duration::from_millis(500));
    assert_eq!(requests.lock().unwrap().len(), 1, "{:?}", firsts(&requests));
    let search = click(&mut client, &session, "Run search");
    assert_eq!(search["navigated"], true, "{search}");
    assert_eq!(requests.lock().unwrap().last().unwrap().0, "GET /search?q=a+b HTTP/1.1");
    assert_eq!(approver.created(), 0, "nobody is asked in this tier");
}
