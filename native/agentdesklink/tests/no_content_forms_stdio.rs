//! Navigations answered without content (HTTP 204/205) keep the page and the session and report a
//! `no_content` warning once; the standard tier submits a plain same-origin GET form as a navigation
//! and refuses every other form. Real Chromium through the stdio server.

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
        Self::launch_with(&[OsStr::new("--managed"), descriptor.as_os_str()], directory)
    }

    fn launch_with(args: &[&OsStr], directory: &Path) -> Self {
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

const HOME: &str = r##"<!doctype html><link rel="icon" href="data:,"><title>Home</title><p>Home page</p>
<a href="/nocontent">Empty link</a> <a href="/blank">Blank link</a> <a href="/to-empty">Redirect link</a> <a href="/next">Next</a>
<form action="/nocontent" method="get"><input name="q" aria-label="Query" value="hello"><button>Search empty</button></form>
<form action="/search" method="get"><input name="q" aria-label="Find" value="rust lang"><button>Search</button></form>
<form action="/save" method="post"><input name="t" aria-label="Title" value="x"><button>Post it</button></form>
<form action="/login" method="get"><input name="u" aria-label="Who" value="me"><input type="password" name="pw" aria-label="Secret" value="p">
  <button>Show matches</button></form>
<form action="/search" method="get"><input name="o" aria-label="Other" value="o"><button formaction="/elsewhere">Override go</button></form>
<button type="button" data-focus="Find">Focus find</button><button type="button" data-focus="Query">Focus query</button>
<button type="button" data-focus="Title">Focus title</button>
<script>
  document.querySelectorAll('[data-focus]').forEach(button => { button.onclick = () =>
    document.querySelector('[aria-label="' + button.dataset.focus + '"]').focus(); });
</script>"##;

fn warnings_of(value: &Value) -> Vec<Value> {
    value["warnings"].as_array().cloned().unwrap_or_default()
}

fn codes(value: &Value) -> Vec<String> {
    warnings_of(value)
        .iter()
        .map(|warning| warning["code"].as_str().unwrap().to_owned())
        .collect()
}

type Requests = Arc<Mutex<Vec<String>>>;

fn site() -> (Site, Requests) {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let site = Site::start(move |head, _| {
        let line = head.lines().next().unwrap();
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next().unwrap(), parts.next().unwrap());
        seen.lock().unwrap().push(format!("{method} {target}"));
        let path = target.split('?').next().unwrap();
        match (method, path) {
            ("GET", "/") => ("200 OK", "text/html; charset=utf-8", HOME.as_bytes().to_vec()),
            ("GET", "/nocontent") => ("204 No Content", "text/html", Vec::new()),
            ("GET", "/blank") => ("205 Reset Content", "text/html", Vec::new()),
            // The writer adds no headers of its own beyond the content type: the second line is the redirect's.
            ("GET", "/to-empty") => ("302 Found", "text/html\r\nLocation: /nocontent", Vec::new()),
            ("GET", "/next") => (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><link rel=\"icon\" href=\"data:,\"><title>Next</title><p>Next page</p>".to_vec(),
            ),
            ("GET", "/search") => (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><link rel=\"icon\" href=\"data:,\"><title>Results</title><p>Search results page</p>".to_vec(),
            ),
            _ => ("200 OK", "text/plain", b"never wanted".to_vec()),
        }
    });
    (site, requests)
}

fn seen(requests: &Requests) -> Vec<String> {
    requests.lock().unwrap().clone()
}

fn launch_standard(directory: &Path, site: &Site, mode: &str) -> Client {
    let launch = descriptor(
        directory,
        json!({"ADL_MCP_PERMISSIONS":json!({
            "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":mode,
        }).to_string()}),
    );
    Client::launch(&launch, directory)
}

fn open_home(client: &mut Client, site: &Site) -> String {
    let opened = client.call("adl_open", json!({"url":format!("{}/", site.origin)}));
    assert_eq!(opened["ok"], true, "{opened}");
    opened["session_id"].as_str().unwrap().to_owned()
}

fn observe(client: &mut Client, session: &str) -> Value {
    client.call("adl_observe", json!({"session_id":session,"view":"semantic"}))
}

fn navigate(client: &mut Client, session: &str, path: &str, site: &Site) -> Value {
    let live = observe(client, session);
    client.call("adl_act", json!({"action":"navigate","session_id":session,
        "expected_revision":live["revision"],"url":format!("{}{path}", site.origin)}))
}

/// The page stays and the session keeps acting: the page is still `Home`, and a link still works.
fn assert_home_kept_and_usable(client: &mut Client, session: &str, why: &str) {
    let page = text(client, session);
    assert!(page.to_string().contains("Home page"), "{why}: {page}");
    assert!(codes(&page).iter().all(|code| code != "no_content"), "{why}: the notice repeats: {page}");
    let live = observe(client, session);
    assert!(live["elements"].as_array().unwrap().iter().any(|element| element["name"] == "Next"), "{why}");
}

/// The document view: the page's text, and what the document refused since the last report.
fn text(client: &mut Client, session: &str) -> Value {
    client.call("adl_observe", json!({"session_id":session}))
}

fn assert_no_content_once(result: &Value, why: &str) {
    assert_eq!(result["ok"], true, "{why}: {result}");
    assert_eq!(codes(result), ["no_content"], "{why}: {result}");
    assert!(warnings_of(result)[0]["message"].as_str().unwrap().contains("204/205"), "{why}");
    assert!(result.get("network_blocked").is_none() && result.get("write_blocked").is_none(), "{why}: {result}");
    assert!(result.get("error").is_none(), "{why}: {result}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn navigate_follow_link_and_click_to_a_204_or_205_keep_the_page_and_the_session() {
    // Old: tests/browser-no-content.test.ts (clicking a link to a 204 or 205 resource, navigate to a 204
    // or 205 URL, a redirect to a 204 resource by click and by navigate).
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch_standard(directory.path(), &site, "standard");
    let session = open_home(&mut client, &site);
    let count = |path: &str| seen(&requests).iter().filter(|row| row.as_str() == path).count();

    for (name, path) in [("Empty link", "/nocontent"), ("Blank link", "/blank")] {
        let started = Instant::now();
        let action = client.action(&session, name, "follow_link");
        let result = client.call("adl_act", action);
        assert_no_content_once(&result, name);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{name}: the action waited {:?} for a document that never comes: {result}",
            started.elapsed()
        );
        assert!(seen(&requests).contains(&format!("GET {path}")), "{name}");
        assert_home_kept_and_usable(&mut client, &session, name);
    }

    // navigate to a 204 and a 205 URL: the document and its element ids are unchanged.
    let before: Vec<Value> = observe(&mut client, &session)["elements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|element| element["id"].clone())
        .collect();
    for path in ["/nocontent", "/blank"] {
        let result = navigate(&mut client, &session, path, &site);
        assert_no_content_once(&result, path);
        let live = observe(&mut client, &session);
        let ids: Vec<Value> = live["elements"].as_array().unwrap().iter().map(|e| e["id"].clone()).collect();
        assert_eq!(ids, before, "{path}: the element ids are unchanged");
        assert_home_kept_and_usable(&mut client, &session, path);
    }

    // A redirect that ends in a 204: by navigate and by link, each hop requested once per action.
    let result = navigate(&mut client, &session, "/to-empty", &site);
    assert_no_content_once(&result, "redirect by navigate");
    let before_click = count("GET /to-empty");
    let action = client.action(&session, "Redirect link", "follow_link");
    let result = client.call("adl_act", action);
    assert_no_content_once(&result, "redirect by link");
    assert_eq!(count("GET /to-empty"), before_click + 1);
    assert_home_kept_and_usable(&mut client, &session, "redirect");

    // The session still navigates: a link that commits carries no such notice.
    let action = client.action(&session, "Next", "follow_link");
    let landed = client.call("adl_act", action);
    assert_eq!(landed["ok"], true, "{landed}");
    assert!(codes(&landed).iter().all(|code| code != "no_content"), "{landed}");
    assert!(text(&mut client, &session).to_string().contains("Next page"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn a_direct_loopback_session_without_scripts_keeps_its_page_on_a_204_too() {
    // The direct (unscoped) session of a loopback origin without scripts fetches documents itself.
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let launch = descriptor(
        directory.path(),
        json!({"ADL_NATIVE_BROWSER_JAVASCRIPT":"0","ADL_MCP_PERMISSIONS":json!({
            "allowLoopback":true,"browserOrigins":[site.origin],"operationMode":"read_only",
        }).to_string()}),
    );
    let mut client = Client::launch(&launch, directory.path());
    let session = open_home(&mut client, &site);
    let result = navigate(&mut client, &session, "/nocontent", &site);
    assert_no_content_once(&result, "navigate");
    assert_home_kept_and_usable(&mut client, &session, "navigate");
    let action = client.action(&session, "Blank link", "follow_link");
    let result = client.call("adl_act", action);
    assert_no_content_once(&result, "follow_link");
    assert_home_kept_and_usable(&mut client, &session, "follow_link");
    assert!(seen(&requests).contains(&"GET /blank".to_owned()), "{:?}", seen(&requests));
    // A document that is not empty still commits.
    let action = client.action(&session, "Next", "follow_link");
    let landed = client.call("adl_act", action);
    assert_eq!(landed["ok"], true, "{landed}");
    assert!(codes(&landed).iter().all(|code| code != "no_content"), "{landed}");
    assert!(text(&mut client, &session).to_string().contains("Next page"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_submits_a_same_origin_get_form_and_a_204_form_keeps_the_page() {
    // Old: browser-no-content.test.ts "a form GET to a 204 endpoint, by click"; browser-navigation.test.ts
    // search forms in standard mode.
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch_standard(directory.path(), &site, "standard");
    let session = open_home(&mut client, &site);

    // A search form submits as a navigation of the session; the query is the browser's encoding.
    let action = client.action(&session, "Search", "click");
    let result = client.call("adl_act", action);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["navigated"], true, "{result}");
    assert!(seen(&requests).contains(&"GET /search?q=rust+lang".to_owned()), "{:?}", seen(&requests));
    assert!(text(&mut client, &session).to_string().contains("Search results page"));

    // A GET form that answers 204: the page stays, the notice comes once, the session still works.
    let session = open_home(&mut client, &site);
    let action = client.action(&session, "Search empty", "click");
    let result = client.call("adl_act", action);
    assert_eq!(result["navigated"], true, "{result}");
    assert_no_content_once(&result, "form get to 204");
    assert!(seen(&requests).contains(&"GET /nocontent?q=hello".to_owned()));
    assert_home_kept_and_usable(&mut client, &session, "form get to 204");
    assert!(!seen(&requests).iter().any(|row| row.starts_with("POST ")));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_refuses_post_forms_and_get_forms_that_are_not_plain() {
    // Old: browser-classification.test.ts / browser-navigation.test.ts submission guards in standard mode.
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch_standard(directory.path(), &site, "standard");
    let session = open_home(&mut client, &site);

    // A POST form: the click is made, the submission is aborted and reported as a blocked write.
    let action = client.action(&session, "Post it", "click");
    let result = client.call("adl_act", action);
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["write_blocked"], true, "{result}");
    assert_eq!(codes(&result), ["method_requires_approval"], "{result}");
    assert_eq!(warnings_of(&result)[0]["method"], "POST", "{result}");
    assert!(result.get("navigated").is_none(), "{result}");
    assert!(!seen(&requests).iter().any(|row| row.starts_with("POST ")), "{:?}", seen(&requests));
    assert_home_kept_and_usable(&mut client, &session, "POST form");

    // A GET form with a password field, and a submit button with a formaction, are not submitted.
    for name in ["Show matches", "Override go"] {
        let action = client.action(&session, name, "click");
        let result = client.call("adl_act", action);
        assert!(result.get("error").is_some(), "{name}: {result}");
        assert!(result.get("navigated").is_none(), "{name}: {result}");
    }
    let rows = seen(&requests);
    assert!(
        !rows.iter().any(|row| row.contains("/login") || row.contains("/elsewhere") || row.starts_with("POST ")),
        "{rows:?}"
    );
    assert_home_kept_and_usable(&mut client, &session, "refused forms");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn read_only_does_not_submit_forms() {
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch_standard(directory.path(), &site, "read_only");
    let session = open_home(&mut client, &site);
    let live = observe(&mut client, &session);
    let search = live["elements"].as_array().unwrap().iter().find(|element| element["name"] == "Search");
    if search.is_some() {
        let action = client.action(&session, "Search", "click");
        let result = client.call("adl_act", action);
        assert!(result.get("error").is_some(), "{result}");
    }
    assert!(!seen(&requests).iter().any(|row| row.contains("/search")), "{:?}", seen(&requests));
    // Navigation (a read) is untouched, and a 204 keeps the page there as well.
    let empty = navigate(&mut client, &session, "/nocontent", &site);
    assert_no_content_once(&empty, "read_only navigate");
    assert_home_kept_and_usable(&mut client, &session, "read_only");
}

/// A direct launch of the standard tier with keys (trusted input on the numeric loopback site).
fn launch_with_keys(directory: &Path, site: &Site) -> Client {
    let config = directory.canonicalize().unwrap().join("keys.json");
    std::fs::write(
        &config,
        json!({"allowLoopback":true,"browserOrigins":[site.origin],"browserExecutable":chromium(),
            "browserJavaScript":true,"allowBrowserDomActions":true,"allowBrowserTrustedClick":true})
        .to_string(),
    )
    .unwrap();
    Client::launch_with(&[OsStr::new("--config"), config.as_os_str()], directory)
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn standard_enter_in_a_field_submits_a_get_form_and_refuses_a_post_form() {
    // Old: browser-no-content.test.ts "a form GET to a 204 endpoint, ... by Enter".
    let (site, requests) = site();
    let directory = tempfile::tempdir().unwrap();
    let mut client = launch_with_keys(directory.path(), &site);
    let session = open_home(&mut client, &site);
    let press = |client: &mut Client, session: &str, name: &str| {
        let mut action = client.action(session, name, "press");
        action["value"] = json!("Enter");
        client.call("adl_act", action)
    };
    let focus = |client: &mut Client, session: &str, name: &str| {
        let action = client.action(session, name, "click");
        let result = client.call("adl_act", action);
        assert_eq!(result["ok"], true, "{name}: {result}");
    };

    // Enter in a field of a GET form to a 204 endpoint: the page stays and the notice comes once.
    focus(&mut client, &session, "Focus query");
    let empty = press(&mut client, &session, "Query");
    assert_eq!(empty["navigated"], true, "{empty}");
    assert_no_content_once(&empty, "Enter, 204");
    assert!(seen(&requests).contains(&"GET /nocontent?q=hello".to_owned()), "{:?}", seen(&requests));
    assert_home_kept_and_usable(&mut client, &session, "Enter, 204");

    // Enter in a search field submits it as a navigation.
    focus(&mut client, &session, "Focus find");
    let found = press(&mut client, &session, "Find");
    assert_eq!(found["navigated"], true, "{found}");
    assert!(seen(&requests).contains(&"GET /search?q=rust+lang".to_owned()), "{:?}", seen(&requests));
    assert!(text(&mut client, &session).to_string().contains("Search results page"));

    // Enter in a field of a POST form is made and refused: nothing is sent.
    let session = open_home(&mut client, &site);
    focus(&mut client, &session, "Focus title");
    let posted = press(&mut client, &session, "Title");
    assert_eq!(posted["ok"], true, "{posted}");
    assert_eq!(posted["write_blocked"], true, "{posted}");
    assert_eq!(codes(&posted), ["method_requires_approval"], "{posted}");
    assert!(posted.get("navigated").is_none(), "{posted}");
    assert!(!seen(&requests).iter().any(|row| row.starts_with("POST ")), "{:?}", seen(&requests));
}
