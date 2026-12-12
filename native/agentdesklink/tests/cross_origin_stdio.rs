//! A browser session that a navigation takes to another origin, over MCP stdio with a real
//! Chromium (set ADL_NATIVE_TEST_CHROMIUM). The sites are loopback ports: cookies ignore the port,
//! so a cookie that was kept or carried would be visible on the other site.
//!
//! Ported from the previous server's tests/default-access-browser.test.ts,
//! tests/browser-cross-origin-redirect.test.ts, tests/browser-navigation-mcp.test.ts and the
//! cross-origin case of tests/browser-redirects.test.ts, with the native rules: no cookies, one
//! same-origin held write per action, and a failed navigation closes the session.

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
        Self::spawn(&[OsStr::new("--managed"), descriptor.as_os_str()], directory, None)
    }

    fn spawn(args: &[&OsStr], directory: &Path, browser: Option<&OsStr>) -> Self {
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
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"cross-origin-test","version":"1"},"capabilities":{}}),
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
            .recv_timeout(Duration::from_secs(45))
            .expect("native MCP reply");
        assert_eq!(response["id"], id);
        response
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let wire = self.rpc("tools/call", json!({"name": name, "arguments":args}));
        serde_json::from_str(wire["result"]["content"][0]["text"].as_str().expect("tool content"))
            .unwrap()
    }

    fn open(&mut self, url: &str) -> Value {
        self.call("adl_open", json!({"url":url}))
    }

    /// The semantic view of the session, every element on one page.
    fn observe(&mut self, session: &str) -> Value {
        let live = self.call("adl_observe", json!({"session_id":session,"view":"semantic","token_budget":8000}));
        assert_eq!(live["ok"], true, "{live}");
        live
    }

    /// What the document reads as (the document view).
    fn text(&mut self, session: &str) -> String {
        self.call("adl_observe", json!({"session_id":session})).to_string()
    }

    fn navigate(&mut self, session: &str, url: &str) -> Value {
        let revision = self.observe(session)["revision"].clone();
        self.call("adl_act", json!({"action":"navigate","session_id":session,"url":url,"expected_revision":revision}))
    }

    fn element(&mut self, session: &str, name: &str) -> Option<(Value, Value)> {
        let live = self.observe(session);
        let found = live["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|element| element["name"] == name)
            .cloned();
        found.map(|element| (element, live["revision"].clone()))
    }

    fn on(&mut self, session: &str, name: &str, action: &str) -> Value {
        let (element, revision) = self.element(session, name).unwrap_or_else(|| panic!("no {name}"));
        self.call("adl_act", json!({"action":action,"session_id":session,"element_id":element["id"],"expected_revision":revision}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Answer = (&'static str, String, String);

/// One loopback site; `serve` answers a method and a path. Records `METHOD path` of every request,
/// with the Cookie header if any request ever carries one.
struct Site {
    origin: String,
    stopped: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn start(serve: impl Fn(&str, &str) -> Answer + Send + 'static) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (stop, seen) = (Arc::clone(&stopped), Arc::clone(&requests));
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
                let header = |wanted: &str| {
                    headers.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case(wanted).then(|| value.trim().to_owned())
                    })
                };
                let length = header("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let mut first = headers.lines().next().unwrap().split_whitespace();
                let (method, path) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
                let cookie = header("cookie").map(|value| format!(" cookie: {value}")).unwrap_or_default();
                seen.lock().unwrap().push(format!("{method} {path}{cookie}"));
                let (status, extra, body) = serve(method, path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { origin, stopped, requests, worker: Some(worker) }
    }

    fn seen(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    fn hits(&self, path: &str) -> usize {
        self.seen().iter().filter(|line| line.split(' ').nth(1) == Some(path)).count()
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

fn launch(directory: &Path, permissions: Value, approval: Option<(&str, &str)>) -> Client {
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
    let mut permissions = permissions;
    permissions["allowLoopback"] = json!(true);
    let mut env = json!({
        "ADL_MCP_PERMISSIONS":permissions.to_string(),
        "ADL_OPERATION_CONTROL":control,
        "ADL_OPERATION_EPOCH":EPOCH,
        "ADL_BROWSER_EXECUTABLE":chromium(),
        "ADL_NATIVE_BROWSER_JAVASCRIPT":"1",
    });
    if let Some((url, token)) = approval {
        env["ADL_APPROVAL_URL"] = json!(url);
        env["ADL_APPROVAL_TOKEN"] = json!(token);
        env["ADL_APPROVAL_EPOCH"] = json!(EPOCH);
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
    Client::launch(&path, directory)
}

fn page(title: &str, body: &str) -> Answer {
    (
        "200 OK",
        "Set-Cookie: server=1; Path=/\r\n".to_owned(),
        format!(
            r#"<!doctype html><title>{title}</title><link rel="icon" href="data:,"><h1>{title}</h1>{body}
<p id="jar"></p><script>
  document.querySelector('#jar').textContent = 'cookies=[' + document.cookie + ']';
  if (location.pathname !== '/') document.cookie = 'script=' + location.port + '; Path=/';
</script>"#
        ),
    )
}

fn redirect(to: &str) -> Answer {
    ("302 Found", format!("Location: {to}\r\nSet-Cookie: hop=1; Path=/\r\n"), String::new())
}

/// A destination: a page with a field, at any path.
fn destination(name: &'static str) -> Site {
    Site::start(move |_, path| {
        page(
            &format!("{name} {path}"),
            r#"<label for="memo">Memo</label><input id="memo" type="text"><a href="/next">Next page</a>"#,
        )
    })
}

/// The site a session starts on: a link and redirects to `other` and `third`, and buttons whose
/// writes a holding tier holds for approval. The answer to `/billing/away` points at `other`.
fn start(other: &Site, third: &Site) -> Site {
    let (other, third) = (other.origin.clone(), third.origin.clone());
    Site::start(move |method, path| match (method, path) {
        ("GET", "/protected") => redirect(&format!("{other}/authorize?state=do-not-report")),
        ("GET", "/to-third") => redirect(&format!("{third}/private/path?token=do-not-report")),
        ("GET", _) => page(
            &format!("Site {path}"),
            &format!(
                r#"<a href="{other}/linked">Other site</a><a href="/local">Local page</a>
<button type="button" id="save">Save record</button>
<button type="button" id="away">Save elsewhere</button><p id="result">ready</p>
<script>
  const result = document.querySelector('#result');
  const send = url => fetch(url, {{method: 'POST', headers: {{'Content-Type': 'application/json'}},
    body: '{{"note":"fixture"}}'}})
    .then(() => {{ result.textContent = 'sent'; }}, () => {{ result.textContent = 'refused'; }});
  document.querySelector('#save').onclick = () => send('/billing/save');
  document.querySelector('#away').onclick = () => send('/billing/away');
</script>"#
            ),
        ),
        (_, "/billing/away") => ("303 See Other", format!("Location: {other}/after\r\n"), String::new()),
        _ => ("200 OK", String::new(), "saved".to_owned()),
    })
}

fn origin_of(observation: &Value) -> String {
    let url = observation["url"].as_str().unwrap_or_else(|| panic!("no url: {observation}"));
    url.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")
}

fn nothing_carried(sites: &[&Site]) {
    for site in sites {
        let seen = site.seen();
        assert!(seen.iter().all(|line| !line.contains("cookie:")), "a request carried a cookie: {seen:?}");
        assert!(seen.iter().all(|line| line.starts_with("GET ")), "a write left: {seen:?}");
    }
}

// default-access-browser.test.ts "broad read-only navigation crosses origins without granting
// writes or physical input"; browser-navigation-mcp.test.ts "explicit navigation / link navigation
// preserves a usable session" (here across origins).
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn all_origins_navigate_follow_link_and_back_move_the_session() {
    let (other, third) = (destination("Other"), destination("Third"));
    let site = start(&other, &third);
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(
        directory.path(),
        json!({"allowAllBrowserOrigins":true,"operationMode":"read_only"}),
        None,
    );
    let opened = client.open(&format!("{}/first", site.origin));
    assert_eq!(opened["ok"], true, "{opened}");
    assert!(opened.get("origin").is_none(), "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    let before = client.observe(&session);
    assert_eq!(origin_of(&before), site.origin);
    let (old_link, _) = client.element(&session, "Other site").expect("a reachable link is listed");
    assert!(old_link["actions"].as_array().unwrap().contains(&json!("follow_link")), "{old_link}");

    // navigate to another origin: the result names the new origin, and only the origin.
    let moved = client.navigate(&session, &format!("{}/page?q=do-not-report", other.origin));
    assert_eq!(moved["ok"], true, "{moved}");
    assert_eq!(moved["origin"], other.origin.as_str(), "{moved}");
    assert!(!moved.to_string().contains("do-not-report"), "{moved}");
    assert!(moved["revision"].as_u64() > before["revision"].as_u64());
    let after = client.observe(&session);
    assert_eq!(origin_of(&after), other.origin);
    let text = client.text(&session);
    assert!(text.contains("Other /page") && text.contains("cookies=[]"), "{text}");

    // What was held of the first origin is gone: its element ids, and a comparison with it.
    let stale = client.call("adl_act", json!({"action":"follow_link","session_id":session,
        "element_id":old_link["id"],"expected_revision":after["revision"]}));
    assert_eq!(stale["error"]["code"], "E_STALE_STATE", "{stale}");
    let since = client.call("adl_observe", json!({"session_id":session,"view":"semantic",
        "since_revision":before["revision"]}));
    assert_eq!(since["error"]["code"], "E_STALE_STATE", "{since}");

    // The grants did not grow: this tier writes nowhere, on either origin.
    let fill = client.observe(&session);
    let memo = fill["elements"].as_array().unwrap().iter().find(|row| row["name"] == "Memo").unwrap().clone();
    let denied = client.call("adl_act", json!({"action":"fill","session_id":session,"element_id":memo["id"],
        "value":"blocked","expected_revision":fill["revision"]}));
    assert_eq!(denied["error"]["code"], "E_POLICY_DENIED", "{denied}");

    // A same-origin navigation on the new origin reports no move.
    let stayed = client.on(&session, "Next page", "follow_link");
    assert_eq!(stayed["ok"], true, "{stayed}");
    assert!(stayed.get("origin").is_none(), "{stayed}");

    // navigate returns, a link leaves again, and back returns across the origins.
    let home = client.navigate(&session, &format!("{}/home", site.origin));
    assert_eq!(home["origin"], site.origin.as_str(), "{home}");
    let text = client.text(&session);
    assert!(text.contains("Site /home") && text.contains("cookies=[]"), "{text}");
    let followed = client.on(&session, "Other site", "follow_link");
    assert_eq!(followed["ok"], true, "{followed}");
    assert_eq!(followed["origin"], other.origin.as_str(), "{followed}");
    assert!(client.text(&session).contains("Other /linked"));
    let revision = client.observe(&session)["revision"].clone();
    let back = client.call("adl_act", json!({"action":"back","session_id":session,"expected_revision":revision}));
    assert_eq!(back["ok"], true, "{back}");
    assert_eq!(back["origin"], site.origin.as_str(), "{back}");
    assert_eq!(origin_of(&client.observe(&session)), site.origin);

    // The address class still decides under the broad grant: nothing private is opened.
    let private = client.navigate(&session, "http://10.0.0.1/");
    assert_eq!(private["error"]["code"], "E_POLICY_DENIED", "{private}");
    assert_eq!(private["error"]["reason"], "origin_not_allowed", "{private}");
    assert_eq!(origin_of(&client.observe(&session)), site.origin, "the session stayed usable");

    nothing_carried(&[&site, &other, &third]);
    assert!(third.seen().is_empty());
}

// browser-cross-origin-redirect.test.ts: "a sign-in through a granted provider goes there and
// back", "a redirect to an origin nobody granted stops at the boundary", "links and navigate still
// cannot open a granted origin by themselves", "from the provider the session may return, and
// nowhere new", "an ungranted provider at the start of a session stops at the boundary".
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn listed_origins_are_reached_by_a_redirect_only() {
    let (other, third) = (destination("Provider"), destination("Third"));
    let site = start(&other, &third);
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(
        directory.path(),
        json!({"browserOrigins":[site.origin, other.origin],"operationMode":"standard"}),
        None,
    );

    // navigate and a link cannot open a listed origin by themselves; the session stays usable.
    let opened = client.open(&format!("{}/", site.origin));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    let direct = client.navigate(&session, &format!("{}/page", other.origin));
    assert_eq!(direct["error"]["code"], "E_POLICY_DENIED", "{direct}");
    assert_eq!(direct["error"]["reason"], "origin_not_allowed", "{direct}");
    assert!(client.element(&session, "Local page").is_some());
    let link = client.element(&session, "Other site");
    assert!(
        link.is_none_or(|(element, _)| !element["actions"].as_array().unwrap().contains(&json!("follow_link"))),
        "a link the session cannot follow is not offered"
    );
    assert!(other.seen().is_empty(), "{:?}", other.seen());

    // A redirect to an origin nobody listed stops at the boundary: nothing reaches it, the
    // failure names no address, and the session is closed like after any failed navigation.
    let refused = client.navigate(&session, &format!("{}/to-third", site.origin));
    assert_eq!(refused["error"]["code"], "E_POLICY_DENIED", "{refused}");
    assert_eq!(refused["error"]["reason"], "redirect_origin_not_allowed", "{refused}");
    assert_eq!(refused["error"]["origin"], third.origin.as_str(), "{refused}");
    assert!(!refused.to_string().contains("do-not-report"), "{refused}");
    assert!(!refused.to_string().contains("/private"), "{refused}");
    assert!(third.seen().is_empty(), "nothing reached it");
    let closed = client.call("adl_observe", json!({"session_id":session}));
    assert_eq!(closed["error"]["code"], "E_TARGET_NOT_FOUND", "{closed}");

    // A session that starts behind a redirect to a listed origin opens on that origin.
    let opened = client.open(&format!("{}/protected", site.origin));
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(opened["origin"], other.origin.as_str(), "{opened}");
    assert!(!opened.to_string().contains("do-not-report"), "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    assert_eq!(origin_of(&client.observe(&session)), other.origin);
    let text = client.text(&session);
    assert!(text.contains("Provider /authorize") && text.contains("cookies=[]"), "{text}");
    assert_eq!((site.hits("/protected"), other.hits("/authorize?state=do-not-report")), (1, 1));

    // From there it may return to the site, and go nowhere new.
    let elsewhere = client.navigate(&session, &format!("{}/page", third.origin));
    assert_eq!(elsewhere["error"]["reason"], "origin_not_allowed", "{elsewhere}");
    let returned = client.navigate(&session, &format!("{}/again", site.origin));
    assert_eq!(returned["ok"], true, "{returned}");
    assert_eq!(returned["origin"], site.origin.as_str(), "{returned}");
    let text = client.text(&session);
    assert!(text.contains("Site /again") && text.contains("cookies=[]"), "{text}");

    // A navigation whose redirect leads to the listed origin moves the session mid-session too.
    let again = client.navigate(&session, &format!("{}/protected", site.origin));
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(again["origin"], other.origin.as_str(), "{again}");
    assert_eq!(origin_of(&client.observe(&session)), other.origin);

    // An origin that is not listed is not opened at all, and a session that would start behind a
    // redirect to it stops at the boundary.
    let unlisted = client.open(&format!("{}/", third.origin));
    assert_eq!(unlisted["error"]["code"], "E_POLICY_DENIED", "{unlisted}");
    let boundary = client.open(&format!("{}/to-third", site.origin));
    assert_eq!(boundary["error"]["reason"], "redirect_origin_not_allowed", "{boundary}");
    assert_eq!(boundary["error"]["origin"], third.origin.as_str(), "{boundary}");
    assert!(!boundary.to_string().contains("do-not-report"), "{boundary}");
    assert!(third.seen().is_empty());
    nothing_carried(&[&site, &other]);
}

/// An approval host whose decision the test sets.
struct Approver {
    origin: String,
    decision: Arc<Mutex<&'static str>>,
    created: Arc<Mutex<Vec<Value>>>,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Approver {
    fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let decision = Arc::new(Mutex::new("pending"));
        let created = Arc::new(Mutex::new(Vec::<Value>::new()));
        let (stop, state, list) = (Arc::clone(&stopped), Arc::clone(&decision), Arc::clone(&created));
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
                let length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let request = headers.lines().next().unwrap_or("").to_owned();
                let mut decision = state.lock().unwrap();
                let mut list = list.lock().unwrap();
                if request.starts_with("POST /v1/requests ") {
                    list.push(serde_json::from_slice(&body).unwrap());
                    *decision = "pending";
                }
                let id = request.split_whitespace().nth(1).unwrap_or("").rsplit('/').next().unwrap().to_owned();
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
                let body = json!({
                    "v":1,"request_id":entry["request_id"],"binding":entry["binding"],
                    "expires_at":entry["expires_at"],"status":*decision,"consumed_now":consume,
                })
                .to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { origin, decision, created, stopped, worker: Some(worker) }
    }
}

impl Drop for Approver {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.worker.take().unwrap().join();
    }
}

// browser-held-writes: a held write belongs to the document it was observed on. A move to another
// origin withdraws it; approving it afterwards sends nothing, to either origin.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn a_pending_held_write_is_withdrawn_when_the_session_moves() {
    let (other, third) = (destination("Other"), destination("Third"));
    let site = start(&other, &third);
    let approver = Approver::start();
    let token = "T".repeat(43);
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(
        directory.path(),
        json!({"allowAllBrowserOrigins":true,"operationMode":"ask"}),
        Some((&approver.origin, &token)),
    );
    let opened = client.open(&format!("{}/", site.origin));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();

    let held = client.on(&session, "Save record", "click");
    assert_eq!(held["status"], "pending", "{held}");
    let request = held["request_id"].clone();
    assert_eq!(approver.created.lock().unwrap().len(), 1);
    assert_eq!(site.hits("/billing/save"), 0);

    let moved = client.navigate(&session, &format!("{}/page", other.origin));
    assert_eq!(moved["ok"], true, "{moved}");
    assert_eq!(moved["origin"], other.origin.as_str(), "{moved}");

    // The approval ended with the origin; a late approval cannot send the write anywhere.
    let status = client.call("adl_approvals", json!({"request_id":request,"session_id":session}));
    assert_ne!(status["requests"][0]["status"], "pending", "{status}");
    *approver.decision.lock().unwrap() = "approved";
    let revision = client.observe(&session)["revision"].clone();
    let commit = client.call("adl_act", json!({"action":"commit","session_id":session,
        "confirmation_id":request,"expected_revision":revision}));
    assert!(commit.get("error").is_some(), "{commit}");
    assert_eq!(origin_of(&client.observe(&session)), other.origin);
    assert_eq!(site.hits("/billing/save") + other.hits("/billing/save"), 0);
    nothing_carried(&[&site, &other, &third]);
}

// browser-redirects.test.ts "ask: /post-away after an approved POST is not followed and may have
// executed": the answer to an approved write is never followed to another origin, also to one the
// session may navigate to.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn the_answer_to_an_approved_write_is_not_followed_to_another_origin() {
    let (other, third) = (destination("Other"), destination("Third"));
    let site = start(&other, &third);
    let approver = Approver::start();
    let token = "T".repeat(43);
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch(
        directory.path(),
        json!({"allowAllBrowserOrigins":true,"operationMode":"ask"}),
        Some((&approver.origin, &token)),
    );
    let opened = client.open(&format!("{}/", site.origin));
    assert_eq!(opened["ok"], true, "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();

    let held = client.on(&session, "Save elsewhere", "click");
    assert_eq!(held["status"], "pending", "{held}");
    *approver.decision.lock().unwrap() = "approved";
    let revision = client.observe(&session)["revision"].clone();
    let sent = client.call("adl_act", json!({"action":"commit","session_id":session,
        "confirmation_id":held["request_id"],"expected_revision":revision}));
    assert_eq!(sent["error"]["code"], "E_WRITE_UNCERTAIN", "{sent}");
    assert_eq!(sent["error"]["may_have_executed"], true, "{sent}");
    assert!(sent.get("origin").is_none(), "{sent}");
    // The write left once, to its own origin; its redirect was not followed.
    assert_eq!(site.seen().iter().filter(|line| line.starts_with("POST /billing/away")).count(), 1);
    assert!(other.seen().is_empty(), "{:?}", other.seen());
    assert!(site.seen().iter().chain(&other.seen()).all(|line| !line.contains("cookie:")));
}

// browser-cross-origin-redirect.test.ts with a policy file: "a sign-in through a granted provider
// goes there and back" (the provider is listed in allowedOrigins and has no target), "a granted
// origin ... is not reached" by opening it, and "the grants of a target do not follow the session
// to the provider". The audit log records the moves without any address.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn a_policy_file_provider_without_a_target_is_passed_through_and_never_opened() {
    let back = Arc::new(Mutex::new(String::new()));
    let home = Arc::clone(&back);
    let provider = Site::start(move |_, path| match path {
        "/continue" => redirect(&format!("{}/home", home.lock().unwrap())),
        _ => page(&format!("Provider {path}"), r#"<a href="/continue">Continue</a>"#),
    });
    let third = destination("Third");
    let site = start(&provider, &third);
    *back.lock().unwrap() = site.origin.clone();
    let directory = tempfile::tempdir().unwrap();
    let policy = directory.path().join("policy.json");
    std::fs::write(
        &policy,
        json!({
            "allowLoopback":true, "allowedOrigins":[site.origin, provider.origin],
            "operationMode":"standard", "auditPath":"audit.jsonl",
            "browserTargets":[{"id":"site","label":"Site","classification":"PUBLIC",
                "url":format!("{}/protected", site.origin),"visual":{"enabled":true}}],
        })
        .to_string(),
    )
    .unwrap();
    let mut client = Client::spawn(
        &[OsStr::new("--config"), policy.as_os_str()],
        directory.path(),
        Some(chromium().as_os_str()),
    );

    // Only the site is a target; the provider is neither listed nor opened.
    let listed = client.call("adl_targets", json!({"surface":"browser"}));
    assert_eq!(listed["targets"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["targets"][0]["origin"], site.origin.as_str());
    assert_eq!(listed["targets"][0]["visual_capture"], true, "{listed}");
    let direct = client.open(&format!("{}/authorize", provider.origin));
    assert_eq!(direct["error"]["code"], "E_POLICY_DENIED", "{direct}");
    assert!(provider.seen().is_empty());

    // The target opens through its redirect, on the provider.
    let opened = client.call("adl_open", json!({"target_id":"site"}));
    assert_eq!(opened["ok"], true, "{opened}");
    assert_eq!(opened["origin"], provider.origin.as_str(), "{opened}");
    // The capture grant of the site's target did not come along.
    assert!(!opened["capabilities"].as_array().unwrap().contains(&json!("capture")), "{opened}");
    let session = opened["session_id"].as_str().unwrap().to_owned();
    assert!(client.text(&session).contains("Provider /authorize"));
    let capture = client.call("adl_capture", json!({"session_id":session}));
    assert!(capture.get("error").is_some(), "{capture}");

    // The session works on the provider, and its link leads back through a redirect.
    let within = client.navigate(&session, &format!("{}/consent", provider.origin));
    assert_eq!(within["ok"], true, "{within}");
    assert!(within.get("origin").is_none(), "{within}");
    let returned = client.on(&session, "Continue", "follow_link");
    assert_eq!(returned["ok"], true, "{returned}");
    assert_eq!(returned["origin"], site.origin.as_str(), "{returned}");
    let text = client.text(&session);
    assert!(text.contains("Site /home") && text.contains("cookies=[]"), "{text}");
    assert_eq!((provider.hits("/continue"), site.hits("/home")), (1, 1));
    // Back on its own origin the session has the target's grants again.
    let capture = client.call("adl_capture", json!({"session_id":session}));
    assert_eq!(capture["ok"], true, "{capture}");

    // From the site, the provider is still not opened by navigate.
    let direct = client.navigate(&session, &format!("{}/authorize", provider.origin));
    assert_eq!(direct["ok"], true, "the session has been there and may return: {direct}");
    assert_eq!(direct["origin"], provider.origin.as_str());
    let unknown = client.navigate(&session, &format!("{}/page", third.origin));
    assert_eq!(unknown["error"]["reason"], "origin_not_allowed", "{unknown}");
    assert!(third.seen().is_empty());
    nothing_carried(&[&site, &provider]);

    drop(client);
    let audit = std::fs::read_to_string(directory.path().join("audit.jsonl")).unwrap();
    let moves = audit.lines().filter(|line| line.contains(r#""event":"origin_changed""#)).count();
    assert_eq!(moves, 3, "{audit}");
    assert!(!audit.contains("127.0.0.1") && !audit.contains("http"), "{audit}");
}
