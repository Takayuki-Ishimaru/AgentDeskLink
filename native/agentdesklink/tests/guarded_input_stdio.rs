//! Hover and the supported keys as ordinary operations of a managed launch (the configuration the
//! VS Code extension writes), over stdio with real Chromium: the standard, ask and all-operations
//! tiers offer them on every granted origin, a read-only launch and a visible browser do not.
//! The design is described in native/chromium-driver/src/guarded_input.rs.
//!
//! The first test reaches its site through a proxy fixture under a private-range address, so the
//! session's origin is not a loopback address; the others use the numeric loopback origin of the
//! fixture directly. Both take the same path: a managed launch grants hover and keys by tier.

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
    time::Duration,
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
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"guarded-input-test","version":"1"},"capabilities":{}}),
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

type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// A menu that only the pointer opens (CSS `:hover`), fields that record their keys, a field whose
/// page moves the focus during a key press, a credential, a consequential button and three forms.
const PAGE: &str = r##"<!doctype html><link rel="icon" href="data:,"><title>Guarded input fixture</title>
<style>body{margin:6px;font:12px sans-serif}p,form{margin:2px 0}input,button{font:12px sans-serif}
#panel{display:none}#menu:hover + #panel{display:block}</style>
<button type="button" id="menu">Products</button><div id="panel"><a href="/pricing">Pricing plans</a></div>
<p><label for="title">Title editor</label><input id="title" type="text" value="abcdef"><button type="button" id="next">Next step</button></p>
<p><label for="jumpy">Jumpy field</label><input id="jumpy" type="text"><label for="landing">Landing field</label><input id="landing" type="text"></p>
<p><label for="token">API token</label><input id="token" type="text"></p>
<p><button type="button" id="delete">Delete account</button></p>
<form method="post" action="/billing/enter-form"><label for="subject">Subject</label><input id="subject" name="subject" type="text" value="s">
  <button name="op" value="go">Save entry</button></form>
<form method="post" action="/billing/danger"><label for="dg">Danger field</label><input id="dg" name="dg" type="text">
  <button>Delete everything</button></form>
<form method="post" action="/billing/solo"><label for="solo">Solo field</label><input id="solo" name="solo" type="text"></form>
<p><button type="button" data-focus="title">Focus title</button><button type="button" data-focus="jumpy">Focus jumpy</button>
<button type="button" data-focus="token">Focus third</button><button type="button" data-focus="delete">Focus fourth</button>
<button type="button" data-focus="subject">Focus subject</button><button type="button" data-focus="dg">Focus danger</button>
<button type="button" data-focus="solo">Focus solo</button></p>
<p id="fires">fires:</p>
<script>
  const fired = name => { document.querySelector("#fires").textContent += " " + name; };
  const node = id => document.getElementById(id);
  document.querySelectorAll("[data-focus]").forEach(button => { button.onclick = () => node(button.dataset.focus).focus(); });
  document.querySelectorAll("input, #next, #delete").forEach(control => control.addEventListener("keydown",
    event => fired(control.id + ":" + event.key + ":" + event.isTrusted)));
  node("landing").addEventListener("keyup", () => fired("landing:keyup"));
  node("jumpy").addEventListener("keydown", () => node("landing").focus());
  node("next").addEventListener("focus", () => fired("next:focus"));
  node("next").onclick = event => fired("next:click:" + event.isTrusted);
  node("delete").onclick = () => fired("delete:click");
  node("menu").addEventListener("pointerover", event => { fired("menu:over:" + event.isTrusted); fetch("/hover-beacon").catch(() => {}); });
  node("title").addEventListener("keydown", () => fetch("/key-beacon", {method: "POST", body: "x"}).catch(() => {}));
</script>"##;

/// The site. It also answers as the proxy of a named origin: a request line with an absolute
/// address is served like its path. Every request that is not a page is recorded with its body.
fn site() -> (Site, Requests) {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let site = Site::start(move |head, body| {
        let line = head.lines().next().unwrap();
        let mut parts = line.split(' ');
        let (method, target) = (parts.next().unwrap(), parts.next().unwrap());
        let path = match target.strip_prefix("http://") {
            Some(rest) => &rest[rest.find('/').unwrap_or(rest.len())..],
            None => target,
        };
        if method == "GET" && path == "/" {
            return ("200 OK", "text/html; charset=utf-8", PAGE.as_bytes().to_vec());
        }
        seen.lock().unwrap().push((line.to_owned(), body.to_vec()));
        ("200 OK", "text/plain", b"saved".to_vec())
    });
    (site, requests)
}

/// An origin that is not a loopback address: a private-range literal that is never contacted,
/// because the fixture is the launch's proxy for it. (A name would have to resolve on the test
/// machine: the driver checks the address class of every destination before it dials.)
const NAMED: &str = "http://192.168.250.250";

/// A managed launch. With `named`, the granted origin is `NAMED` and the fixture is its proxy.
fn launch(
    directory: &Path,
    site: &Site,
    approver: Option<&Approver>,
    permissions: Value,
    named: bool,
    headless: bool,
) -> (Client, String) {
    let mut permissions = permissions;
    let origin = if named { NAMED.to_owned() } else { site.origin.clone() };
    permissions["allowLoopback"] = json!(!named);
    permissions["allowPrivateNetwork"] = json!(named);
    permissions["browserOrigins"] = json!([origin]);
    let mut env = json!({"ADL_MCP_PERMISSIONS":permissions.to_string()});
    let mut settings = json!({"browserHeadless":headless});
    if named {
        settings["browserProxyServer"] = json!(site.origin);
        settings["browserProxyConnectByHostname"] = json!(true);
    }
    env["ADL_MCP_RUNTIME_SETTINGS"] = json!(settings.to_string());
    if let Some(approver) = approver {
        env["ADL_APPROVAL_URL"] = json!(approver.site.origin);
        env["ADL_APPROVAL_TOKEN"] = json!(approver.token);
        env["ADL_APPROVAL_EPOCH"] = json!(EPOCH);
    }
    (Client::launch(&descriptor(directory, env), directory), origin)
}

fn open(client: &mut Client, origin: &str) -> (String, Value) {
    let opened = client.call("adl_open", json!({"url":format!("{origin}/")}));
    assert_eq!(opened["ok"], true, "{opened}");
    (opened["session_id"].as_str().unwrap().to_owned(), opened)
}

fn fires(client: &mut Client, session: &str) -> String {
    let text = page_text(client, session);
    let start = text.find("fires:").unwrap_or_else(|| panic!("no fire log: {text}"));
    let rest = &text[start..];
    rest[..rest.find(['"', '\\']).unwrap_or(rest.len())].trim().to_owned()
}

fn focus(client: &mut Client, session: &str, name: &str) {
    let focused = click(client, session, name);
    assert_eq!(focused["status"], "applied", "{name}: {focused}");
}

fn press(client: &mut Client, session: &str, name: &str, key: &str) -> Value {
    act(client, session, name, "press", json!({"value":key}))
}

fn hover(client: &mut Client, session: &str, name: &str) -> Value {
    act(client, session, name, "hover", json!({}))
}

fn rows(client: &mut Client, session: &str) -> Vec<Value> {
    client.call("adl_observe", json!({"session_id":session,"view":"semantic"}))["elements"]
        .as_array()
        .unwrap()
        .clone()
}

/// The actions the observation offers for the element with this name.
fn offered(rows: &[Value], name: &str) -> Vec<String> {
    let row = rows
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("no {name}: {rows:?}"));
    row["actions"]
        .as_array()
        .map(|actions| actions.iter().map(|action| action.as_str().unwrap().to_owned()).collect())
        .unwrap_or_default()
}

fn offers(rows: &[Value], name: &str, action: &str) -> bool {
    offered(rows, name).iter().any(|offered| offered == action)
}

fn has(list: &Value, name: &str) -> bool {
    list.as_array().is_some_and(|list| list.iter().any(|entry| entry == name))
}

fn act_enum(client: &mut Client) -> Value {
    let listed = client.rpc("tools/list", json!({}));
    listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "adl_act")
        .unwrap()["inputSchema"]["properties"]["action"]["enum"]
        .clone()
}

fn firsts(requests: &Requests) -> Vec<String> {
    requests.lock().unwrap().iter().map(|(first, _)| first.clone()).collect()
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_hover_opens_a_menu_and_supported_keys_reach_the_focused_control_of_a_non_loopback_origin() {
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let (mut client, origin) =
        launch(directory.path(), &site, None, json!({"operationMode":"standard"}), true, true);
    assert_eq!(origin, NAMED);

    // The launch says what it offers: in adl_capabilities, in the schema of adl_act and at adl_open.
    let capabilities = client.call("adl_capabilities", json!({}));
    let browser = &capabilities["adapters"]["browser"];
    assert!(has(&browser["actions"], "hover") && has(&browser["actions"], "press"), "{capabilities}");
    assert_eq!(browser["hover_and_keys_on_granted_origins"], true, "{capabilities}");
    assert_eq!(browser["trusted_click_on_configured_loopback"], false);
    let actions = act_enum(&mut client);
    assert!(has(&actions, "hover") && has(&actions, "press"), "{actions}");
    let (session, opened) = open(&mut client, &origin);
    assert!(has(&opened["capabilities"], "hover") && has(&opened["capabilities"], "press"), "{opened}");
    assert_eq!(opened["trusted_click"], false, "{opened}");

    // The observation offers them where the tier allows: not on a consequential button, not on a
    // credential; a field offers keys (Tab and Enter included), a button both.
    let listed = rows(&mut client, &session);
    assert!(offers(&listed, "Products", "hover"), "{listed:?}");
    assert!(offers(&listed, "Title editor", "press"), "{listed:?}");
    assert!(offers(&listed, "Next step", "press") && offers(&listed, "Next step", "hover"), "{listed:?}");
    for name in ["Delete account", "API token"] {
        assert!(!offers(&listed, name, "hover") && !offers(&listed, name, "press"), "{name}: {listed:?}");
    }
    assert!(!listed.iter().any(|row| row["name"] == "Pricing plans"), "{listed:?}");

    // Hover: the pointer really is over the button, so the stylesheet opens the menu; the read
    // the page's handler starts is not sent.
    let hovered = hover(&mut client, &session, "Products");
    assert_eq!(hovered["status"], "applied", "{hovered}");
    let listed = rows(&mut client, &session);
    assert!(listed.iter().any(|row| row["name"] == "Pricing plans"), "{listed:?}");
    assert!(fires(&mut client, &session).contains("menu:over:true"));

    // Keys reach the focused, observed control as trusted events.
    focus(&mut client, &session, "Focus title");
    for key in ["ArrowLeft", "Escape", "Home"] {
        let pressed = press(&mut client, &session, "Title editor", key);
        assert_eq!(pressed["status"], "applied", "{key}: {pressed}");
        assert!(fires(&mut client, &session).contains(&format!("title:{key}:true")), "{key}");
    }
    // Tab moves the focus to the next control, and Enter activates the button it reached.
    let tabbed = press(&mut client, &session, "Title editor", "Tab");
    assert_eq!(tabbed["status"], "applied", "{tabbed}");
    assert!(fires(&mut client, &session).contains("title:Tab:true next:focus"));
    let entered = press(&mut client, &session, "Next step", "Enter");
    assert_eq!(entered["status"], "applied", "{entered}");
    let seen = fires(&mut client, &session);
    assert!(seen.ends_with("next:Enter:true next:click:true"), "{seen}");

    // Keys outside the supported set are refused before anything is sent.
    focus(&mut client, &session, "Focus title");
    let before = fires(&mut client, &session);
    for key in ["a", "F5", "Delete", "Control+A", "Shift+Tab", ""] {
        let refused = press(&mut client, &session, "Title editor", key);
        assert_eq!(refused["error"]["code"], "E_INVALID_ARGUMENT", "{key:?}: {refused}");
    }
    // A key that is not at the focused control is refused too.
    let elsewhere = press(&mut client, &session, "Jumpy field", "ArrowLeft");
    assert!(elsewhere.get("error").is_some(), "{elsewhere}");
    assert_eq!(fires(&mut client, &session), before);

    // Consequential and sensitive targets: neither hover nor a key, although they have the focus.
    focus(&mut client, &session, "Focus fourth");
    for reply in [
        press(&mut client, &session, "Delete account", "Enter"),
        press(&mut client, &session, "Delete account", "Space"),
        hover(&mut client, &session, "Delete account"),
    ] {
        assert!(reply.get("error").is_some(), "{reply}");
    }
    focus(&mut client, &session, "Focus third");
    let secret = press(&mut client, &session, "API token", "ArrowLeft");
    assert_eq!(secret["error"]["code"], "E_PRIVACY_BLOCKED", "{secret}");
    assert_eq!(fires(&mut client, &session), before);

    // The page moves the focus during the press: the guard stops it, the key-up is never sent to
    // the field the page chose, and the result says the action was interrupted.
    focus(&mut client, &session, "Focus jumpy");
    let interrupted = press(&mut client, &session, "Jumpy field", "ArrowLeft");
    assert_eq!(interrupted["error"]["code"], "E_ACTION_UNCERTAIN", "{interrupted}");
    let seen = fires(&mut client, &session);
    assert!(seen.ends_with("jumpy:ArrowLeft:true") && !seen.contains("landing:"), "{seen}");

    // Enter in a field of a POST form submits it. The standard tier sends no write: the browser's
    // submission is stopped by the proxy and the result says so (the same as clicking the form's
    // submit button in standard); other keys still work. The request log below proves nothing left.
    focus(&mut client, &session, "Focus subject");
    let entered = press(&mut client, &session, "Subject", "Enter");
    assert_eq!(entered["status"], "applied", "{entered}");
    assert_eq!(entered["write_blocked"], true, "{entered}");
    assert_eq!(entered["save"]["state"], "draft_unsaved", "{entered}");
    let moved = press(&mut client, &session, "Subject", "Home");
    assert_eq!(moved["status"], "applied", "{moved}");
    assert!(fires(&mut client, &session).ends_with("subject:Home:true"));
    thread::sleep(Duration::from_millis(300));

    // Everything went to the non-loopback origin through the proxy, and nothing the page tried to
    // send during a hover or a key press left the browser.
    let seen = firsts(&requests);
    assert!(seen.iter().all(|line| line.starts_with(&format!("GET {NAMED}:80/"))), "{seen:?}");
    assert!(!seen.iter().any(|line| line.contains("beacon") || line.contains("billing")), "{seen:?}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn read_only_and_visible_launches_offer_neither_hover_nor_keys() {
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let (mut client, origin) = launch(directory.path(), &site, None, json!({}), false, true);
    let capabilities = client.call("adl_capabilities", json!({}));
    let browser = &capabilities["adapters"]["browser"];
    assert!(!has(&browser["actions"], "hover") && !has(&browser["actions"], "press"), "{capabilities}");
    assert_eq!(browser["hover_and_keys_on_granted_origins"], false);
    let actions = act_enum(&mut client);
    assert!(!has(&actions, "hover") && !has(&actions, "press"), "{actions}");
    let (session, opened) = open(&mut client, &origin);
    assert_eq!(opened["read_only"], true, "{opened}");
    assert!(!has(&opened["capabilities"], "hover") && !has(&opened["capabilities"], "press"), "{opened}");
    let listed = rows(&mut client, &session);
    for row in &listed {
        assert!(!has(&row["actions"], "hover") && !has(&row["actions"], "press"), "{row}");
    }
    for (name, action, extra) in [
        ("Products", "hover", json!({})),
        ("Title editor", "press", json!({"value":"ArrowLeft"})),
        ("Title editor", "press", json!({"value":"Tab"})),
    ] {
        let refused = act(&mut client, &session, name, action, extra);
        let code = refused["error"]["code"].as_str().unwrap_or_default();
        assert!(matches!(code, "E_POLICY_DENIED" | "E_UNSUPPORTED_ACTION"), "{name} {action}: {refused}");
    }
    assert_eq!(fires(&mut client, &session), "fires:");
    assert!(requests.lock().unwrap().is_empty());
    drop(client);

    // A visible browser can receive a person's input, which the guard could not tell from its
    // own: the standard tier keeps its DOM actions there and offers no hover and no keys.
    let directory = tempfile::tempdir().unwrap();
    let (mut client, _) =
        launch(directory.path(), &site, None, json!({"operationMode":"standard"}), false, false);
    let capabilities = client.call("adl_capabilities", json!({}));
    let browser = &capabilities["adapters"]["browser"];
    assert_eq!(browser["headless"], false, "{capabilities}");
    assert!(has(&browser["actions"], "click"), "{capabilities}");
    assert!(!has(&browser["actions"], "hover") && !has(&browser["actions"], "press"), "{capabilities}");
    assert_eq!(browser["hover_and_keys_on_granted_origins"], false);
    let actions = act_enum(&mut client);
    assert!(has(&actions, "click") && !has(&actions, "hover") && !has(&actions, "press"), "{actions}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn ask_enter_in_a_field_of_a_managed_session_is_held_until_it_is_approved() {
    let (site, requests) = site();
    let approver = approver();
    let directory = tempfile::tempdir().unwrap();
    let (mut client, origin) =
        launch(directory.path(), &site, Some(&approver), json!({"operationMode":"ask"}), false, true);
    let (session, opened) = open(&mut client, &origin);
    assert!(has(&opened["capabilities"], "hover") && has(&opened["capabilities"], "press"), "{opened}");

    // Hover and plain keys need no approval in this tier either.
    let hovered = hover(&mut client, &session, "Products");
    assert_eq!(hovered["status"], "applied", "{hovered}");
    assert!(rows(&mut client, &session).iter().any(|row| row["name"] == "Pricing plans"));
    focus(&mut client, &session, "Focus title");
    let pressed = press(&mut client, &session, "Title editor", "End");
    assert_eq!(pressed["status"], "applied", "{pressed}");
    assert_eq!(approver.created(), 0);

    // Enter in a field of a form is the form's submission: held with the browser's own encoding.
    focus(&mut client, &session, "Focus subject");
    let first = press(&mut client, &session, "Subject", "Enter");
    assert_eq!(first["status"], "pending", "{first}");
    let summary = approver.last_summary();
    assert_eq!(summary["target"], "POST /billing/enter-form");
    assert_eq!(summary["details"], json!([
        "Body (application/x-www-form-urlencoded)",
        r#"Field "subject" = "s""#,
        r#"Field "op" = "go""#,
    ]));
    assert!(requests.lock().unwrap().is_empty());
    // Pressing again while it waits sends no second key and asks nobody again.
    let again = press(&mut client, &session, "Subject", "Enter");
    assert_eq!(again["request_id"], first["request_id"], "{again}");
    assert_eq!(again["already_pending"], true, "{again}");
    assert_eq!(approver.created(), 1);
    let seen = fires(&mut client, &session);
    assert!(seen.ends_with("title:End:true subject:Enter:true"), "{seen}");

    approver.set("approved");
    let sent = commit(&mut client, &session, &first["request_id"]);
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200);
    assert_eq!(*requests.lock().unwrap(), [(
        "POST /billing/enter-form HTTP/1.1".to_owned(), b"subject=s&op=go".to_vec(),
    )]);

    // Denied: nothing is sent.
    focus(&mut client, &session, "Focus subject");
    let second = press(&mut client, &session, "Subject", "Enter");
    assert_eq!(second["status"], "pending", "{second}");
    approver.set("denied");
    let denied = press(&mut client, &session, "Subject", "Enter");
    assert_eq!(denied["error"]["code"], "E_APPROVAL_DENIED", "{denied}");
    assert_eq!(requests.lock().unwrap().len(), 1);

    // Enter on a consequential button is its activation: refused like a click on it, in this tier
    // too, before any key.
    focus(&mut client, &session, "Focus fourth");
    let before = fires(&mut client, &session);
    let activated = press(&mut client, &session, "Delete account", "Enter");
    assert!(activated.get("error").is_some(), "{activated}");
    assert_eq!(fires(&mut client, &session), before);

    // A form without a default button: no key is sent.
    focus(&mut client, &session, "Focus solo");
    let before = fires(&mut client, &session);
    let refused = press(&mut client, &session, "Solo field", "Enter");
    assert!(refused.get("error").is_some(), "{refused}");
    assert_eq!(fires(&mut client, &session), before);
    // A form whose default button is consequential: the button is judged like a click on it, so
    // this tier asks about its submission, and a denial sends nothing.
    focus(&mut client, &session, "Focus danger");
    let danger = press(&mut client, &session, "Danger field", "Enter");
    assert_eq!(danger["status"], "pending", "{danger}");
    assert_eq!(approver.last_summary()["target"], "POST /billing/danger");
    approver.set("denied");
    let refused = press(&mut client, &session, "Danger field", "Enter");
    assert_eq!(refused["error"]["code"], "E_APPROVAL_DENIED", "{refused}");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(requests.lock().unwrap().len(), 1, "{:?}", firsts(&requests));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn all_operations_sends_the_submission_of_enter_at_once() {
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let (mut client, origin) = launch(directory.path(), &site, None,
        json!({"operationMode":"standard","allowAllOperations":true}), false, true);
    let (session, opened) = open(&mut client, &origin);
    assert!(has(&opened["capabilities"], "hover") && has(&opened["capabilities"], "press"), "{opened}");
    let hovered = hover(&mut client, &session, "Products");
    assert_eq!(hovered["status"], "applied", "{hovered}");
    focus(&mut client, &session, "Focus subject");
    let sent = press(&mut client, &session, "Subject", "Enter");
    assert_eq!(sent["status"], "sent", "{sent}");
    assert_eq!(sent["result"]["http_status"], 200, "{sent}");
    assert_eq!(*requests.lock().unwrap(), [(
        "POST /billing/enter-form HTTP/1.1".to_owned(), b"subject=s&op=go".to_vec(),
    )]);
}

// The same guard on a public HTTPS page, when one is named: the launch, the injected scripts and
// a hover do not depend on the scheme or on the address of the origin.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM and ADL_NATIVE_TEST_PUBLIC_ORIGIN to test public HTTPS"]
fn standard_hover_works_on_a_public_https_page() {
    let origin = std::env::var("ADL_NATIVE_TEST_PUBLIC_ORIGIN").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let permissions = json!({"operationMode":"standard","allowAllBrowserOrigins":true});
    let launch = descriptor(directory.path(), json!({"ADL_MCP_PERMISSIONS":permissions.to_string()}));
    let mut client = Client::launch(&launch, directory.path());
    let opened = client.call("adl_open", json!({"url":origin}));
    assert_eq!(opened["ok"], true, "{opened}");
    assert!(has(&opened["capabilities"], "hover") && has(&opened["capabilities"], "press"), "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    let listed = rows(&mut client, &session);
    let target = listed
        .iter()
        .find(|row| has(&row["actions"], "hover"))
        .unwrap_or_else(|| panic!("no hover target: {listed:?}"))["name"]
        .as_str()
        .unwrap()
        .to_owned();
    // A public page may still be settling (late styles move the target): a stale proof is retried
    // from a fresh observation, as a caller would.
    let mut hovered = hover(&mut client, &session, &target);
    for _ in 0..3 {
        if hovered["error"]["code"] != "E_STALE_STATE" {
            break;
        }
        thread::sleep(Duration::from_millis(500));
        hovered = hover(&mut client, &session, &target);
    }
    assert_eq!(hovered["status"], "applied", "{target}: {hovered}");
}

/// A link below the fold (the structure of example.com on a short headless viewport: a centred box
/// with a paragraph that holds the only link, well past the bottom of the first screen) is scrolled
/// into view and hovered: it has no hit-test point until then, and the guard proves it again after.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_hover_reaches_a_link_below_the_fold() {
    const TALL: &str = r##"<!doctype html><link rel="icon" href="data:,"><title>Below the fold</title>
<style>body{background:#eee;margin:0;font-family:sans-serif}
div{width:600px;margin:150vh auto 15vh;padding:2em;background:#fdfdff;border-radius:.5em}
a:link,a:visited{color:#38488f;text-decoration:none}</style>
<div><h1>Tall page</h1><p>Text.</p><p><a href="/more">Learn more</a></p></div>
<p id="fires">fires:</p>
<script>document.querySelector("a").addEventListener("pointerover", event => { document.querySelector("#fires").textContent += " over:" + event.isTrusted; });</script>"##;
    let site = Site::start(|head, _| {
        let line = head.lines().next().unwrap();
        if line.starts_with("GET / ") {
            return ("200 OK", "text/html; charset=utf-8", TALL.as_bytes().to_vec());
        }
        ("200 OK", "text/plain", b"more".to_vec())
    });
    let directory = tempfile::tempdir().unwrap();
    let (mut client, origin) =
        launch(directory.path(), &site, None, json!({"operationMode":"standard"}), false, true);
    let (session, _) = open(&mut client, &origin);
    let listed = rows(&mut client, &session);
    assert!(offers(&listed, "Learn more", "hover"), "{listed:?}");
    let hovered = hover(&mut client, &session, "Learn more");
    assert_eq!(hovered["status"], "applied", "{hovered}");
    assert!(fires(&mut client, &session).contains("over:true"));
}
