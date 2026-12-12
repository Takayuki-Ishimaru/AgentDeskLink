//! The settings panel end to end: the real sidecar (`agentdesklink
//! --host-extension`), the real `media/settings.js` and the real markup in a
//! real Chromium, joined by a fake host bridge.
//!
//! ```text
//! sidecar  <--stdio, protocol 1-->  this test  <--adl-chromium-driver-->  Chromium
//!   panel.open / panel.post            (the shim)            page: markup + settings.js
//!   panel.message                                                   + bridge
//! ```
//!
//! The bridge is the only test code inside the page. It provides
//! `acquireVsCodeApi()` and two elements:
//!
//! * `#bridge-in`: the test fills a render of the sidecar into it (in parts of
//!   at most 4 KiB, the limit of a guarded fill) and the bridge dispatches it
//!   as the `message` event a webview would get.
//! * `#bridge-out`: after every delivery, posted message and user action the
//!   bridge writes what the page holds (posted messages, the webview state,
//!   the focused element, every element with an id) as base64 of JSON, which
//!   the test reads from the page text.
//!
//! The page keeps the panel's own Content-Security-Policy, so the script runs
//! under the rules of a webview: no inline handlers, no network. The driver
//! closes the page's network after the first interaction, which is why the
//! bridge uses the DOM in both directions.
//!
//! The user's actions are real ones through the driver (pointer click, fill,
//! check, select), found by element id or accessible name. Enter is the one
//! exception: the bridge dispatches the key event (see ).
//!
//! These tests replace the behaviour of the old script that the 45 tests of
//! `tests/extension/webview.test.cjs` exercised on a fake DOM; each test
//! names the old tests it covers. What is shown for a given state is checked
//! without a browser in `extension_host::panel_render::tests`.

#[path = "support/vscode_peer.rs"]
mod vscode_peer;

use adl_chromium_driver::{BrowserOptions, Chromium};
use base64::Engine;
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use vscode_peer::{Message, Options, Reply, Shim, VsCodePeer};

const DEFAULTS_STATE: &str = "agentdesklink.permissionDefaults.v011";
const SETTINGS: [&str; 23] = [
    "enabled",
    "syncClients",
    "autoUpdate",
    "checkForUpdates",
    "sessionIdleMinutes",
    "browserHeadless",
    "browserProxyServer",
    "browserProxyConnectByHostname",
    "operationMode",
    "browserOrigins",
    "browserResourceOrigins",
    "allowPersonalData",
    "desktopAppId",
    "desktopAppPath",
    "allowAllOperations",
    "allowPhysicalInput",
    "allowUnredactedImages",
    "allowLoopback",
    "allowPrivateNetwork",
    "allowAllBrowserOrigins",
    "allowAllApplications",
    "consequentialAllowLabels",
    "consequentialDenyLabels",
];

/// The largest value of one guarded fill is 4096 bytes; the envelope takes a few.
const PART_BYTES: usize = 3_900;

const BRIDGE: &str = r#"(function () {
  const posted = [];
  let saved, delivered = 0, parts = '', lastPart = '', serial = 0, enter = null;
  const out = () => document.getElementById('bridge-out');
  // The page text the driver reads is limited to 32,000 bytes, so the state
  // is kept short: base64, and only what differs from the usual.
  const encode = text => {
    let binary = '';
    for (const byte of new TextEncoder().encode(text)) binary += String.fromCharCode(byte);
    return btoa(binary);
  };
  function facts(el) {
    const fact = {};
    if (el.hidden === true) fact.hidden = true;
    if (el.disabled === true) fact.disabled = true;
    if (el.type === 'checkbox') fact.checked = el.checked;
    if ('value' in el && el.localName !== 'li' && el.localName !== 'button') fact.value = el.value;
    if (el.localName === 'details') fact.open = el.open;
    for (const name of ['aria-busy', 'aria-label', 'title', 'data-done']) {
      if (el.hasAttribute(name)) fact[name] = el.getAttribute(name);
    }
    if (el.localName === 'ul') {
      fact.rows = Array.from(el.children, li => {
        // A row that is created again loses its serial number.
        if (!li.bridgeSerial) li.bridgeSerial = ++serial;
        return {
          key: li.dataset.key, serial: li.bridgeSerial, cls: li.className, title: li.getAttribute('title'),
          cells: Array.from(li.children, cell => ({
            tag: cell.localName, text: cell.textContent, cls: cell.className,
            // Text only: nothing in the cell was parsed as markup.
            plain: cell.childElementCount === 0,
            disabled: cell.disabled === true, label: cell.getAttribute('aria-label'),
            focused: cell === document.activeElement,
          })),
        };
      });
    } else if (!el.querySelector('[id]') && el.textContent) {
      fact.text = el.textContent;
    }
    return fact;
  }
  function dump() {
    const elements = {};
    for (const el of document.querySelectorAll('[id]')) {
      if (!el.id.startsWith('bridge-')) elements[el.id] = facts(el);
    }
    const active = document.activeElement;
    out().textContent = 'ADL<' + encode(JSON.stringify({
      posted, saved: saved === undefined ? null : saved, delivered, lang: document.documentElement.lang,
      active: active ? active.id || active.getAttribute('aria-label') || active.localName : '',
      images: document.images.length, scripts: document.scripts.length, pwned: window.__pwned === true,
      enter, elements,
    })) + '>ADL';
  }
  window.acquireVsCodeApi = () => ({
    postMessage: message => { posted.push(JSON.parse(JSON.stringify(message))); dump(); },
    getState: () => saved,
    setState: value => { saved = JSON.parse(JSON.stringify(value)); dump(); },
  });
  // Filling the bridge focuses it. A webview's message does not move focus,
  // so focus goes back to where it was unless the script itself moved it.
  const bridge = document.getElementById('bridge-in');
  let before = null;
  bridge.addEventListener('focusin', event => {
    event.stopPropagation();
    before = event.relatedTarget;
  }, true);
  bridge.addEventListener('input', event => {
    event.stopPropagation();
    const value = bridge.value;
    if (value === lastPart) return;
    lastPart = value;
    if (value.startsWith('!enter|')) {
      const id = value.split('|')[2];
      const key = new KeyboardEvent('keydown', { key: 'Enter', bubbles: true, cancelable: true });
      document.getElementById(id).dispatchEvent(key);
      enter = [id, key.defaultPrevented];
      setTimeout(dump, 0);
      return;
    }
    parts += value.slice(value.indexOf('|') + 1, -2);
    if (value.endsWith('$')) {
      const message = JSON.parse(parts);
      parts = '';
      window.dispatchEvent(new MessageEvent('message', { data: message }));
      delivered += 1;
    }
    setTimeout(() => {
      if (document.activeElement === bridge) {
        if (before && before.isConnected) before.focus();
        else bridge.blur();
      }
      dump();
    }, 0);
  });
  for (const type of ['click', 'change', 'input', 'focusin', 'toggle']) {
    document.addEventListener(type, () => setTimeout(dump, 0), true);
  }
  window.addEventListener('load', dump);
})();"#;

fn chromium() -> PathBuf {
    std::env::var_os("ADL_NATIVE_TEST_CHROMIUM")
        .map(PathBuf::from)
        .expect("set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable")
}

fn media(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../media")
        .join(name);
    fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// Serves the panel page and the three files of `media/` it loads.
struct Server {
    origin: String,
    page: Arc<Mutex<String>>,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let page = Arc::new(Mutex::new(String::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (html, seen, stopping) = (Arc::clone(&page), Arc::clone(&requests), Arc::clone(&stop));
        thread::spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0_u8; 1];
                while !request.ends_with(b"\r\n\r\n") && request.len() < 16_384 {
                    match stream.read(&mut byte) {
                        Ok(1) => request.push(byte[0]),
                        _ => break,
                    }
                }
                let line = String::from_utf8_lossy(&request)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                seen.lock().unwrap().push(line.clone());
                let path = line.split(' ').nth(1).unwrap_or("");
                let (status, kind, body) = match path {
                    "/panel" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        html.lock().unwrap().clone().into_bytes(),
                    ),
                    "/media/settings.js" => (
                        "200 OK",
                        "text/javascript; charset=utf-8",
                        media("settings.js"),
                    ),
                    "/media/settings.css" => {
                        ("200 OK", "text/css; charset=utf-8", media("settings.css"))
                    }
                    "/media/brand-mark.png" => ("200 OK", "image/png", media("brand-mark.png")),
                    _ => ("404 Not Found", "text/plain", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self {
            origin,
            page,
            requests,
            stop,
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// The sidecar, the page and the bridge between them.
struct Lab {
    peer: VsCodePeer,
    browser: Chromium,
    server: Server,
    cancel: AtomicBool,
    /// Messages of the page already passed on to the sidecar.
    forwarded: usize,
    /// Renders delivered to the page.
    delivered: u64,
    /// Parts filled into the bridge so far (each needs a different text).
    parts: u64,
    /// Every render the sidecar posted, delivered or not.
    renders: Vec<Value>,
    /// How many renders were replaced by a newer one before delivery.
    skipped: usize,
    storage: tempfile::TempDir,
}

fn decode(text: &str) -> Option<Value> {
    let start = text.find("ADL<")? + 4;
    let end = start + text[start..].find(">ADL")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&text[start..end])
        .ok()?;
    let mut dump: Value = serde_json::from_slice(&bytes).ok()?;
    // The bridge leaves out what is false or empty.
    for element in dump["elements"].as_object_mut()?.values_mut() {
        for (key, usual) in [
            ("hidden", json!(false)),
            ("disabled", json!(false)),
            ("text", json!("")),
        ] {
            if element.get(key).is_none() && !(key == "text" && element.get("rows").is_some()) {
                element[key] = usual;
            }
        }
    }
    Some(dump)
}

impl Lab {
    /// Starts a sidecar for a trusted workspace with these workspace
    /// settings and opens its panel in Chromium.
    fn open(settings: &[(&str, Value)]) -> Self {
        Self::open_with(settings, |_| {})
    }

    fn open_with(settings: &[(&str, Value)], adjust: impl FnOnce(&mut Shim)) -> Self {
        let storage = tempfile::tempdir().unwrap();
        let root = storage.path().canonicalize().unwrap();
        let mut shim = Shim::default();
        for key in SETTINGS {
            shim.declare(key, Value::Null);
        }
        // The restrictive defaults of an old workspace: only what a test
        // sets is granted.
        shim.workspace_state
            .insert(DEFAULTS_STATE.into(), json!("legacy"));
        shim.global_state
            .insert(DEFAULTS_STATE.into(), json!("fresh"));
        for (key, value) in settings {
            shim.config.get_mut(*key).unwrap().workspace = Some(value.clone());
        }
        adjust(&mut shim);
        fs::create_dir_all(root.join("extension")).unwrap();
        fs::create_dir_all(root.join("storage")).unwrap();
        let mut peer = VsCodePeer::start(Options {
            extension_path: root.join("extension").to_string_lossy().into_owned(),
            global_storage_path: root.join("storage").to_string_lossy().into_owned(),
            auto: false,
            shim,
            ..Options::default()
        });
        let server = Server::start();
        let id = peer.request(
            "panel.open",
            json!({"cspSource": server.origin, "resources": {
                "css": format!("{}/media/settings.css", server.origin),
                "js": format!("{}/media/settings.js", server.origin),
                "brand": format!("{}/media/brand-mark.png", server.origin),
            }}),
        );
        let mut lab_renders = Vec::new();
        let html = loop {
            match peer
                .next(vscode_peer::WAIT)
                .expect("panel.open is answered")
            {
                Message::Response {
                    id: answered,
                    result,
                } if answered == id => {
                    break result.expect("panel.open succeeds")["html"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                }
                Message::Notification { method, params } if method == "panel.post" => {
                    lab_renders.push(params["message"].clone());
                }
                Message::Request { id, method, params } => {
                    Self::answer(&mut peer, id, &method, &params);
                }
                _ => {}
            }
        };
        // The page is the panel's own markup; only the bridge is added.
        let nonce = html
            .split_once("script-src 'nonce-")
            .map(|(_, rest)| rest[..rest.find('\'').unwrap()].to_owned())
            .expect("the markup has a nonce policy");
        let script = format!("<script nonce=\"{nonce}\" src=");
        assert_eq!(html.matches(&script).count(), 1);
        let page = html
            .replacen(
                "<body>",
                "<body><input id=\"bridge-in\" aria-label=\"bridge-in\"><pre id=\"bridge-out\"></pre>",
                1,
            )
            .replacen(
                &script,
                &format!(
                    "<script nonce=\"{nonce}\">{BRIDGE}</script>{script}"
                ),
                1,
            );
        *server.page.lock().unwrap() = page;
        let cancel = AtomicBool::new(false);
        // Clicks are real pointer clicks (they focus what they hit) and keys
        // are real keys; fills, checks and selects are DOM actions.
        let browser = Chromium::open_scoped_with_trusted_click(
            &chromium(),
            &format!("{}/panel", server.origin),
            &BrowserOptions {
                allowed_origins: vec![server.origin.clone()],
                resource_origins: Vec::new(),
                allow_loopback: true,
                javascript: true,
            },
            false,
            &cancel,
        )
        .expect("Chromium opens the panel page");
        let mut lab = Self {
            peer,
            browser,
            server,
            cancel,
            forwarded: 0,
            delivered: 0,
            parts: 0,
            renders: lab_renders,
            skipped: 0,
            storage,
        };
        lab.sync();
        lab
    }

    /// Answers one request of the sidecar as VS Code would.
    fn answer(peer: &mut VsCodePeer, id: u64, method: &str, params: &Value) {
        let (reply, changed) = peer.shim.apply(method, params);
        if let Some(keys) = changed {
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            peer.host_changed("config", &keys);
        }
        match reply {
            Reply::Result(result) => peer.respond(id, result),
            Reply::Error { code, message } => peer.respond_error(id, &code, &message),
            Reply::Hold => {}
        }
    }

    /// Reads the sidecar until it has been quiet for `quiet`; returns the
    /// newest render it posted, as a stalled shim would keep only that one.
    fn drain(&mut self, quiet: Duration) -> Option<Value> {
        let mut newest = None;
        while let Some(message) = self.peer.next(quiet) {
            match message {
                Message::Request { id, method, params } => {
                    Self::answer(&mut self.peer, id, &method, &params);
                }
                Message::Notification { method, params } if method == "panel.post" => {
                    self.renders.push(params["message"].clone());
                    if newest.replace(params["message"].clone()).is_some() {
                        self.skipped += 1;
                    }
                }
                _ => {}
            }
        }
        assert!(
            !self.peer.closed,
            "the sidecar ended: {}",
            self.peer.stderr()
        );
        newest
    }

    /// What the bridge reports about the page.
    fn page(&mut self) -> Value {
        let until = Instant::now() + Duration::from_secs(15);
        loop {
            let read = self.browser.snapshot_with_cancel(&self.cancel);
            if let Some(dump) = read.as_ref().ok().and_then(|page| decode(&page.text)) {
                return dump;
            }
            assert!(
                Instant::now() < until,
                "the bridge wrote no state: {read:?}; requests: {:?}",
                self.server.requests.lock().unwrap()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// The driver's reference of a control, by element id or accessible name.
    fn reference(&mut self, name: &str) -> String {
        let observed = self
            .browser
            .observe_semantics_with_cancel(&self.cancel)
            .expect("the page can be observed");
        observed
            .elements
            .iter()
            .find(|element| element.label == name || element.hints.iter().any(|hint| hint == name))
            .map(|element| element.reference.clone())
            .unwrap_or_else(|| {
                let known: Vec<_> = observed
                    .elements
                    .iter()
                    .map(|element| (&element.label, &element.hints))
                    .collect();
                panic!(
                    "no control {name:?} among {known:?} (truncated: {})",
                    observed.truncated
                )
            })
    }

    /// Delivers one render to the page through the bridge.
    fn deliver(&mut self, render: &Value) {
        let text = render.to_string();
        let mut parts = Vec::new();
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(PART_BYTES);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            parts.push(&rest[..end]);
            rest = &rest[end..];
        }
        let last = parts.len() - 1;
        for (index, part) in parts.into_iter().enumerate() {
            self.parts += 1;
            let value = format!(
                "{}|{part}|{}",
                self.parts,
                if index == last { '$' } else { '+' }
            );
            let reference = self.reference("bridge-in");
            self.browser
                .fill_observed_with_guard(&reference, &value, &self.cancel, &|| true)
                .expect("the bridge takes a part of the render");
        }
        self.delivered += 1;
        let dump = self.page();
        assert_eq!(
            dump["delivered"], self.delivered,
            "the render reached the script"
        );
    }

    /// Passes messages on in both directions until nothing moves any more;
    /// returns the state of the page.
    fn sync(&mut self) -> Value {
        let until = Instant::now() + Duration::from_secs(120);
        let mut pending: Option<Value> = None;
        loop {
            assert!(Instant::now() < until, "the panel did not settle");
            let dump = self.page();
            let posted = dump["posted"].as_array().unwrap();
            let moved = posted.len() > self.forwarded;
            for message in &posted[self.forwarded..] {
                self.peer
                    .notify("panel.message", json!({ "message": message }));
            }
            self.forwarded = posted.len();
            let quiet = Duration::from_millis(if moved { 700 } else { 350 });
            if let Some(newer) = self.drain(quiet)
                && pending.replace(newer).is_some()
            {
                self.skipped += 1;
            }
            match pending.take() {
                Some(render) => self.deliver(&render),
                None if !moved => return dump,
                None => {}
            }
        }
    }

    /// A change the user made in VS Code itself (settings editor, trust).
    fn host_changes(&mut self, cause: &str, keys: &[&str]) -> Value {
        self.peer.host_changed(cause, keys);
        self.sync()
    }

    fn click(&mut self, name: &str) -> Value {
        let reference = self.reference(name);
        self.browser
            .click_observed_with_guard(&reference, &self.cancel, &|| true)
            .unwrap_or_else(|error| panic!("click {name}: {error:?}"));
        self.sync()
    }

    /// Types text into a field (replacing what it holds) without leaving it.
    fn fill(&mut self, name: &str, text: &str) -> Value {
        let reference = self.reference(name);
        self.browser
            .fill_observed_with_guard(&reference, text, &self.cancel, &|| true)
            .unwrap_or_else(|error| panic!("fill {name}: {error:?}"));
        self.sync()
    }

    fn check(&mut self, name: &str, checked: bool) -> Value {
        let reference = self.reference(name);
        self.browser
            .check_observed_with_guard(&reference, checked, &self.cancel, &|_| true, &|| true)
            .unwrap_or_else(|error| panic!("check {name}: {error:?}"));
        self.sync()
    }

    fn select(&mut self, name: &str, value: &str) -> Value {
        let reference = self.reference(name);
        self.browser
            .select_observed_with_guard(&reference, value, &self.cancel, &|_| true, &|| true)
            .unwrap_or_else(|error| panic!("select {name}={value}: {error:?}"));
        self.sync()
    }

    /// Enter in a field. The driver sends keys only to controls whose focus
    /// order it can prove, which a page with collapsible groups is not, so
    /// the bridge dispatches the key event at the field.
    fn press_enter(&mut self, id: &str) -> Value {
        self.parts += 1;
        let value = format!("!enter|{}|{id}", self.parts);
        let reference = self.reference("bridge-in");
        self.browser
            .fill_observed_with_guard(&reference, &value, &self.cancel, &|| true)
            .expect("the bridge takes a key");
        let dump = self.sync();
        assert_eq!(
            dump["enter"],
            json!([id, true]),
            "the key reached the field and was handled"
        );
        dump
    }

    /// `(key, value, target)` of every setting the sidecar wrote, in order.
    fn writes(&self) -> Vec<(String, Value, String)> {
        self.peer
            .shim
            .seen
            .iter()
            .filter(|(method, _)| method == "config.update")
            .map(|(_, params)| {
                (
                    params["key"].as_str().unwrap().to_owned(),
                    params["value"].clone(),
                    params["target"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// Requests of the sidecar with this method so far.
    fn asked(&self, method: &str) -> Vec<Value> {
        self.peer
            .shim
            .seen
            .iter()
            .filter(|(other, _)| other == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    fn posted(dump: &Value) -> Vec<Value> {
        dump["posted"].as_array().unwrap().clone()
    }

    /// A file that passes as a desktop application.
    fn fake_app(&self, name: &str) -> String {
        let file = self
            .storage
            .path()
            .canonicalize()
            .unwrap()
            .join(format!("{name}.exe"));
        fs::write(&file, "app").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let text = file.to_string_lossy().into_owned();
        text.strip_prefix(r"\\?\")
            .map(str::to_owned)
            .unwrap_or(text)
    }
}

fn write(key: &str, value: Value) -> (String, Value, String) {
    (key.to_owned(), value, "workspace".to_owned())
}

fn el<'a>(dump: &'a Value, id: &str) -> &'a Value {
    let element = &dump["elements"][id];
    assert!(element.is_object(), "no element {id}");
    element
}

fn text(dump: &Value, id: &str) -> String {
    el(dump, id)["text"].as_str().unwrap_or("").to_owned()
}

/// The texts of the cells of one row of a keyed list.
fn row(dump: &Value, list: &str, index: usize) -> Vec<String> {
    el(dump, list)["rows"][index]["cells"]
        .as_array()
        .unwrap_or_else(|| panic!("{list} has no row {index}: {}", el(dump, list)))
        .iter()
        .map(|cell| cell["text"].as_str().unwrap().to_owned())
        .collect()
}

const HOSTILE: &str = "<img src=x onerror=\"window.__pwned=true\">";

/// The script applies renders (language, text, attributes, lists), forwards
/// input, never treats text as markup, leaves a field alone while the user
/// types in it and keeps focus across renders.
///
/// Covers from `webview.test.cjs`: 'language switch selects the host
/// language, translates dynamic text, and posts no host message' and 'the
/// summary is re-rendered when the display language changes and posts nothing
/// to the host' (contract change: one presentation message, no setting
/// written), 'loopback input only suggests an explicit grant and grant
/// controls stay workspace locked', 'loopback and private-network hints
/// disappear once their grant is enabled', 'browser origins can be added and
/// removed using text-only rows', 'a successful origin add clears the input
/// and a rejected add keeps it for correction', 'resource origins use a
/// separate text-only list and a distinct message', 'the summary lists
/// origins as text, abbreviates long lists and names other grants that are
/// on', 'republishing the grant list after a use keeps keyboard focus on the
/// same revoke button' (keyed rows), 'removed update source controls post
/// nothing and errors are displayed as text'.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn the_script_renders_text_only_forwards_input_and_keeps_edits_and_focus() {
    let mut lab = Lab::open(&[]);
    let first = lab.sync();
    assert_eq!(
        Lab::posted(&first)[0],
        json!({"type": "ready"}),
        "a new webview has no saved state"
    );
    assert_eq!(first["lang"], "en");
    assert_eq!(el(&first, "ui-language")["value"], "en");
    assert_eq!(el(&first, "enabled")["checked"], false);
    assert_eq!(el(&first, "enabled")["disabled"], false);
    assert_eq!(
        text(&first, "ai-summary"),
        "MCP is off in this workspace, so the AI can do nothing."
    );
    assert_eq!(text(&first, "operation-mode-standard"), "Standard");
    assert_eq!(
        el(&first, "emergency-stop")["title"],
        "Stop running operations immediately"
    );
    assert_eq!(
        el(&first, "setup-dismiss")["aria-label"],
        "Dismiss the setup steps"
    );
    assert_eq!(el(&first, "setup-checklist")["hidden"], false);
    assert_eq!(el(&first, "setup-step-mcp")["data-done"], "false");
    assert_eq!(el(&first, "resume-operations")["hidden"], true);
    assert_eq!(el(&first, "grants-details")["open"], false);
    assert_eq!(first["images"], 1, "the brand mark is the only image");
    assert_eq!(first["scripts"], 2, "the bridge and settings.js");
    assert!(
        lab.server
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("GET /media/settings.js ")),
        "the page loaded the real script"
    );

    // Language: one presentation message; the host renders again.
    let japanese = lab.select("ui-language", "ja");
    assert_eq!(
        Lab::posted(&japanese).last().unwrap(),
        &json!({"type": "ui.language", "language": "ja"})
    );
    assert_eq!(japanese["lang"], "ja");
    assert_eq!(
        text(&japanese, "ai-summary"),
        "このワークスペースでは MCP が無効です。AI は何もできません。"
    );
    assert_eq!(text(&japanese, "operation-mode-standard"), "標準");
    assert_eq!(
        el(&japanese, "setup-dismiss")["aria-label"],
        "セットアップの手順を閉じる"
    );
    assert_eq!(text(&japanese, "setup-progress"), "0/3 完了");
    let english = lab.select("ui-language", "en");
    assert_eq!(english["lang"], "en");
    assert_eq!(text(&english, "setup-progress"), "0 of 3 done");

    // A checklist button takes the user to the field (a focus instruction).
    let focused = lab.click("setup-go-origin");
    assert_eq!(
        Lab::posted(&focused).last().unwrap(),
        &json!({"type": "ui.setupGo", "step": "origin"})
    );
    assert_eq!(focused["active"], "origin-input");
    // Typing an origin: the text goes to the host as a presentation message,
    // the hint appears, the group with the grant opens, the field keeps the
    // text and the focus, and no grant is given.
    let typed = lab.fill("origin-input", "http://localhost:3000");
    assert_eq!(
        Lab::posted(&typed).last().unwrap(),
        &json!({"type": "ui.originInput", "origin": "http://localhost:3000"})
    );
    assert_eq!(el(&typed, "loopback-suggestion")["hidden"], false);
    assert_eq!(el(&typed, "private-network-suggestion")["hidden"], true);
    assert_eq!(el(&typed, "grants-details")["open"], true);
    assert_eq!(el(&typed, "origin-input")["value"], "http://localhost:3000");
    assert_eq!(el(&typed, "allow-loopback")["checked"], false);
    assert_eq!(
        typed["active"], "origin-input",
        "focus stays in the field being edited"
    );
    let private = lab.fill("origin-input", "http://192.168.1.10");
    assert_eq!(el(&private, "loopback-suggestion")["hidden"], true);
    assert_eq!(el(&private, "private-network-suggestion")["hidden"], false);
    // The grant itself, from the group that opened: the hint goes with it.
    let granted = lab.check("allow-private-network", true);
    assert_eq!(
        Lab::posted(&granted).last().unwrap(),
        &json!({"type": "setAllowPrivateNetwork", "enabled": true})
    );
    assert_eq!(el(&granted, "allow-private-network")["checked"], true);
    assert_eq!(el(&granted, "private-network-suggestion")["hidden"], true);
    assert_eq!(el(&granted, "origin-input")["value"], "http://192.168.1.10");

    // Adding: the accepted text leaves the input, a rejected one stays.
    // Enter in the field is the Add button (the field still has the focus).
    lab.fill("origin-input", "https://Example.com/");
    let added = lab.press_enter("origin-input");
    assert_eq!(
        Lab::posted(&added).last().unwrap(),
        &json!({"type": "addBrowserOrigin", "origin": "https://Example.com/"})
    );
    assert_eq!(
        row(&added, "origins-list", 0),
        ["https://example.com", "Remove"]
    );
    assert_eq!(
        el(&added, "origin-input")["value"],
        "",
        "the saved origin clears the input"
    );
    assert_eq!(text(&added, "origins-error"), "");
    lab.fill("origin-input", "https://bad.example/path");
    let rejected = lab.click("origin-add");
    assert_eq!(
        el(&rejected, "origin-input")["value"],
        "https://bad.example/path"
    );
    assert!(text(&rejected, "origins-error").contains("Failed to save browser origins"));
    assert_eq!(
        el(&rejected, "origins-list")["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    lab.fill("origin-input", "https://second.example");
    let entered = lab.click("origin-add");
    assert_eq!(
        Lab::posted(&entered).last().unwrap(),
        &json!({"type": "addBrowserOrigin", "origin": "https://second.example"})
    );
    assert_eq!(
        row(&entered, "origins-list", 1)[0],
        "https://second.example"
    );
    assert_eq!(el(&entered, "origin-input")["value"], "");
    assert_eq!(
        lab.writes(),
        [
            write("allowPrivateNetwork", json!(true)),
            write("browserOrigins", json!(["https://example.com"])),
            write(
                "browserOrigins",
                json!(["https://example.com", "https://second.example"])
            ),
        ]
    );

    // Focus is kept across a render: the user is on a row's button when the
    // list is published again (here because a removal failed to save). The
    // rows are the same elements as before, not new ones.
    let serials = |dump: &Value| -> Vec<(Value, Value)> {
        el(dump, "origins-list")["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (row["key"].clone(), row["serial"].clone()))
            .collect()
    };
    let before = serials(&entered);
    assert_eq!(before.len(), 2);
    lab.peer
        .shim
        .failures
        .entry("config.update".into())
        .or_default()
        .push_back(("failed".into(), "read-only settings".into()));
    let label = "Remove origin https://second.example";
    let kept = lab.click(label);
    assert_eq!(
        Lab::posted(&kept).last().unwrap(),
        &json!({"type": "removeBrowserOrigin", "origin": "https://second.example"})
    );
    assert!(text(&kept, "origins-error").contains("read-only settings"));
    assert_eq!(
        serials(&kept),
        before,
        "a failed removal leaves every row in place"
    );
    let button = &el(&kept, "origins-list")["rows"][1]["cells"][1];
    assert_eq!(button["label"], label);
    assert_eq!(
        (kept["active"].clone(), button["focused"].clone()),
        (json!(label), json!(true)),
        "the button the user pressed is still the focused element after the renders"
    );
    // A removal that succeeds: the other row is still the same element.
    let removed = lab.click("Remove origin https://example.com");
    assert_eq!(serials(&removed), before[1..]);
    assert_eq!(text(&removed, "origins-error"), "");
    assert_eq!(
        lab.writes().last().unwrap(),
        &write("browserOrigins", json!(["https://second.example"]))
    );

    // Hostile strings from settings.json are shown as text, never run.
    lab.peer
        .shim
        .config
        .get_mut("browserOrigins")
        .unwrap()
        .workspace = Some(json!([HOSTILE, "https://second.example"]));
    lab.peer
        .shim
        .config
        .get_mut("desktopAppId")
        .unwrap()
        .workspace = Some(json!(HOSTILE));
    lab.peer
        .shim
        .config
        .get_mut("browserResourceOrigins")
        .unwrap()
        .workspace = Some(json!([format!("{HOSTILE} / x")]));
    let hostile = lab.host_changes(
        "config",
        &["browserOrigins", "desktopAppId", "browserResourceOrigins"],
    );
    assert_eq!(row(&hostile, "origins-list", 0)[0], HOSTILE);
    let cell = &el(&hostile, "origins-list")["rows"][0]["cells"][0];
    assert_eq!(cell["tag"], "span");
    assert_eq!(
        cell["plain"], true,
        "the cell holds text only, no element: {cell}"
    );
    assert_eq!(cell["text"], HOSTILE);
    assert_eq!(text(&hostile, "desktop-state"), HOSTILE);
    assert_eq!(
        row(&hostile, "resource-origins-list", 0)[0],
        format!("{HOSTILE} / x")
    );
    assert_eq!(hostile["images"], 1, "no image element was created");
    assert_eq!(hostile["scripts"], 2);
    assert_eq!(hostile["pwned"], false);
    // The row that stayed moved down and is still the same element.
    let after = serials(&hostile);
    assert_eq!(after.len(), 2);
    assert_eq!(after[1], before[1]);
    assert_ne!(after[0].1, before[0].1);
    // Nothing but the settings the user asked for was written.
    assert!(
        lab.asked("state.update")
            .iter()
            .all(|update| update["key"] == DEFAULTS_STATE)
    );
    assert!(
        lab.writes()
            .iter()
            .all(|(key, _, _)| key == "allowPrivateNetwork" || key == "browserOrigins")
    );
    eprintln!(
        "renders posted: {}, delivered: {}, replaced before delivery: {}",
        lab.renders.len(),
        lab.delivered,
        lab.skipped
    );
}

/// The desktop pair: an edit survives renders, Save writes the path first,
/// Clear empties the fields at once and removes the id first, Enter saves.
///
/// Covers from `webview.test.cjs`: 'desktop app inputs, browse and save post
/// only typed values and keep unsaved edits', 'browse keeps an existing ID on
/// Windows and Linux unless it is empty', 'physical input and unredacted
/// image toggles post their own messages and stay workspace locked',
/// 'collapsed groups open by themselves for problems and elevated grants,
/// once, so the user can close them'; and from `contract.test.cjs`: 'the
/// desktop app pair is validated, written as trusted workspace settings (path
/// first, ID first when clearing) and echoed to the webview', 'Browse fills
/// the webview from the picked file and saves nothing'.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn the_desktop_pair_keeps_edits_and_is_saved_path_first_and_cleared_id_first() {
    // Physical input is on, so the desktop group opens by itself.
    let mut lab = Lab::open(&[("allowPhysicalInput", json!(true))]);
    let first = lab.sync();
    assert_eq!(el(&first, "desktop-details")["open"], true);
    assert_eq!(el(&first, "allow-physical-input")["checked"], true);
    assert_eq!(el(&first, "desktop-app-id")["value"], "");
    assert_eq!(text(&first, "desktop-state"), "Not set");
    assert!(
        text(&first, "desktop-os-hint")
            .starts_with("Linux: the app ID is the AT-SPI application name")
    );
    let file = lab.fake_app("tool");
    let other = lab.fake_app("other");

    // The user starts typing; a render for an unrelated change arrives.
    lab.fill("desktop-app-id", "typed-id");
    lab.peer.shim.config.get_mut("autoUpdate").unwrap().global = Some(json!(true));
    let edited = lab.host_changes("config", &["autoUpdate"]);
    assert_eq!(
        el(&edited, "auto-update")["checked"],
        true,
        "the render was applied"
    );
    assert_eq!(
        el(&edited, "desktop-app-id")["value"],
        "typed-id",
        "but not to the field being edited"
    );
    // A value saved elsewhere does not overwrite the edit either: both
    // fields of the pair are one edit.
    lab.peer
        .shim
        .config
        .get_mut("desktopAppPath")
        .unwrap()
        .workspace = Some(json!(other));
    lab.peer
        .shim
        .config
        .get_mut("desktopAppId")
        .unwrap()
        .workspace = Some(json!("elsewhere"));
    let elsewhere = lab.host_changes("config", &["desktopAppPath", "desktopAppId"]);
    assert_eq!(text(&elsewhere, "desktop-state"), "elsewhere");
    assert_eq!(el(&elsewhere, "desktop-app-id")["value"], "typed-id");
    assert_eq!(el(&elsewhere, "desktop-app-path")["value"], "");

    // Browse: the picked file fills the path; the id the user typed stays.
    lab.peer.shim.dialogs.push_back(Reply::Result(json!(other)));
    let picked = lab.click("desktop-browse");
    assert_eq!(
        Lab::posted(&picked).last().unwrap(),
        &json!({"type": "browseDesktopApp"})
    );
    assert_eq!(el(&picked, "desktop-app-path")["value"], other);
    assert_eq!(el(&picked, "desktop-app-id")["value"], "typed-id");
    assert!(!text(&picked, "desktop-notice").is_empty());
    let dialog = lab.asked("ui.openDialog").pop().unwrap();
    assert_eq!(dialog["canSelectFiles"], true);
    assert_eq!(dialog["canSelectFolders"], false);
    assert!(lab.writes().is_empty(), "nothing is saved until Save");

    // Save: the path is written first, then the id.
    lab.fill("desktop-app-path", &format!("  {file}  "));
    let saved = lab.click("desktop-save");
    assert_eq!(
        Lab::posted(&saved).last().unwrap(),
        &json!({"type": "setDesktopApp", "appId": "typed-id", "appPath": format!("  {file}  ")})
    );
    assert_eq!(
        lab.writes(),
        [
            write("desktopAppPath", json!(file)),
            write("desktopAppId", json!("typed-id"))
        ],
        "the id never exists without a path"
    );
    assert_eq!(el(&saved, "desktop-app-id")["value"], "typed-id");
    assert_eq!(
        el(&saved, "desktop-app-path")["value"],
        file,
        "the saved value replaced the typed one"
    );
    assert_eq!(text(&saved, "desktop-state"), "typed-id");
    assert_eq!(text(&saved, "desktop-error"), "");
    assert_eq!(text(&saved, "desktop-notice"), "");
    assert_eq!(el(&saved, "desktop-save")["disabled"], false);
    // The edit is over: the fields follow the saved state again.
    lab.peer
        .shim
        .config
        .get_mut("desktopAppId")
        .unwrap()
        .workspace = Some(json!("renamed"));
    let renamed = lab.host_changes("config", &["desktopAppId"]);
    assert_eq!(el(&renamed, "desktop-app-id")["value"], "renamed");

    // An invalid pair is refused next to the fields and what was typed stays.
    lab.fill("desktop-app-id", "a*b");
    let refused = lab.press_enter("desktop-app-id");
    assert_eq!(
        Lab::posted(&refused).last().unwrap(),
        &json!({"type": "setDesktopApp", "appId": "a*b", "appPath": file}),
        "Enter in a field saves"
    );
    assert!(text(&refused, "desktop-error").contains("Wildcards are not allowed"));
    assert_eq!(el(&refused, "desktop-app-id")["value"], "a*b");
    assert_eq!(lab.writes().len(), 2);

    // Clear: both fields are emptied at once, and the id is removed first.
    let cleared = lab.click("desktop-clear");
    assert_eq!(
        Lab::posted(&cleared).last().unwrap(),
        &json!({"type": "clearDesktopApp"})
    );
    assert_eq!(
        lab.writes()[2..],
        [
            write("desktopAppId", json!("")),
            write("desktopAppPath", json!(""))
        ],
        "clearing removes the id first"
    );
    assert_eq!(el(&cleared, "desktop-app-id")["value"], "");
    assert_eq!(el(&cleared, "desktop-app-path")["value"], "");
    assert_eq!(text(&cleared, "desktop-state"), "Not set");
    assert_eq!(text(&cleared, "desktop-error"), "");

    // The toggles of the group send their own messages.
    let physical = lab.check("allow-physical-input", false);
    assert_eq!(
        Lab::posted(&physical).last().unwrap(),
        &json!({"type": "setAllowPhysicalInput", "enabled": false})
    );
    assert_eq!(el(&physical, "allow-physical-input")["checked"], false);
    assert_eq!(
        lab.writes().last().unwrap(),
        &write("allowPhysicalInput", json!(false))
    );
}

/// Refusals, failures and confirmations as the user meets them.
///
/// Covers from `webview.test.cjs`: 'webview synchronizes saved toggles and
/// locks only workspace settings without trust', 'emergency stop posts
/// immediately and stays enabled despite trust lock and unrelated busy
/// flags', 'resume button appears only while stopped and posts
/// resumeOperations', 'the native tier selector shows the saved tier
/// independently of current enforcement', 'the checklist can be dismissed,
/// stays dismissed through the webview state API, and can be shown again',
/// 'checklist buttons open any collapsed group, scroll to and focus the right
/// control, and change no setting', 'session idle timeout control sends whole
/// minutes and stays locked without trust', 'headless and public proxy
/// controls keep their runtime values in the webview only'; and from
/// `contract.test.cjs`: 'untrusted or empty panel refuses workspace writes
/// and saving failure is surfaced', 'permission tier can move directly from
/// legacy all to standard and confirms all in the native host', 'allow all
/// lists what becomes possible without approval and Cancel keeps the
/// previous tier'.
#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn refusals_failures_and_confirmations_reach_the_user() {
    let mut lab = Lab::open(&[("browserOrigins", json!(["https://example.com"]))]);

    // A save that fails: the error is shown and the checkbox shows the saved
    // state again.
    lab.peer
        .shim
        .failures
        .entry("config.update".into())
        .or_default()
        .push_back(("failed".into(), "read-only settings".into()));
    let failed = lab.check("enabled", true);
    assert_eq!(
        Lab::posted(&failed).last().unwrap(),
        &json!({"type": "setEnabled", "enabled": true})
    );
    assert_eq!(
        text(&failed, "enabled-error"),
        "Failed to save setting (enabled): read-only settings"
    );
    assert_eq!(
        el(&failed, "enabled")["checked"],
        false,
        "a failed save restores the saved state"
    );
    assert_eq!(el(&failed, "enabled")["disabled"], false);
    let toast = lab
        .asked("ui.message")
        .pop()
        .expect("the failure is also a notification");
    assert_eq!(toast["level"], "error");
    assert_eq!(toast["modal"], false);
    let saved = lab.check("enabled", true);
    assert_eq!(text(&saved, "enabled-error"), "");
    assert_eq!(el(&saved, "enabled")["checked"], true);
    assert_eq!(el(&saved, "setup-step-mcp")["data-done"], "true");
    assert_eq!(lab.writes().last().unwrap(), &write("enabled", json!(true)));

    // The checklist: a step's button reveals and focuses its control, and
    // dismissing is kept in the webview's own state.
    assert_eq!(el(&saved, "setup-go-tier")["hidden"], false);
    let gone = lab.click("setup-go-tier");
    assert_eq!(
        Lab::posted(&gone).last().unwrap(),
        &json!({"type": "ui.setupGo", "step": "tier"})
    );
    assert_eq!(gone["active"], "operation-mode");
    let dismissed = lab.click("setup-dismiss");
    assert_eq!(el(&dismissed, "setup-checklist")["hidden"], true);
    assert_eq!(el(&dismissed, "setup-reopen")["hidden"], false);
    assert_eq!(dismissed["saved"], json!({"setupDismissed": true}));
    assert_eq!(
        dismissed["active"], "setup-reopen",
        "focus moves to the control that shows it again"
    );
    let reopened = lab.click("setup-reopen");
    assert_eq!(el(&reopened, "setup-checklist")["hidden"], false);
    assert_eq!(reopened["saved"], json!({"setupDismissed": false}));
    assert_eq!(reopened["active"], "setup-go-tier", "the first open step");
    let writes = lab.writes().len();

    // All operations: cancelling the confirmation changes nothing, and the
    // selector shows the saved tier again.
    lab.peer.shim.messages.push_back(Reply::Result(Value::Null));
    let cancelled = lab.select("operation-mode", "all");
    assert_eq!(
        Lab::posted(&cancelled).last().unwrap(),
        &json!({"type": "setOperationMode", "mode": "all"})
    );
    let modal = lab.asked("ui.message").pop().unwrap();
    assert_eq!(modal["modal"], true);
    assert_eq!(modal["level"], "warning");
    assert!(
        modal["detail"]
            .as_str()
            .unwrap()
            .contains("Cancel keeps your current permission tier unchanged.")
    );
    assert_eq!(
        modal["items"],
        json!([{"id": "allow-all", "title": "すべて許可 / Allow all", "close": false}])
    );
    assert_eq!(lab.writes().len(), writes, "cancelling writes nothing");
    assert_eq!(el(&cancelled, "operation-mode")["value"], "read_only");
    assert_eq!(el(&cancelled, "operation-mode")["disabled"], false);
    assert_eq!(text(&cancelled, "operation-mode-error"), "");
    // Confirming writes the tier.
    lab.peer
        .shim
        .messages
        .push_back(Reply::Result(json!("allow-all")));
    let confirmed = lab.select("operation-mode", "all");
    assert_eq!(
        lab.writes()[writes..],
        [write("allowAllOperations", json!(true))]
    );
    assert_eq!(el(&confirmed, "operation-mode")["value"], "all");
    // A limited tier needs no confirmation.
    let standard = lab.select("operation-mode", "standard");
    assert_eq!(
        lab.writes()[writes + 1..],
        [
            write("allowAllOperations", json!(false)),
            write("allowPhysicalInput", json!(false)),
            write("operationMode", json!("standard")),
        ]
    );
    assert_eq!(el(&standard, "operation-mode")["value"], "standard");
    assert_eq!(
        lab.asked("ui.message")
            .iter()
            .filter(|message| message["modal"] == true)
            .count(),
        2
    );

    // Emergency stop and resume.
    let stopped = lab.click("emergency-stop");
    assert_eq!(
        Lab::posted(&stopped).last().unwrap(),
        &json!({"type": "emergencyStop"})
    );
    assert_eq!(el(&stopped, "resume-operations")["hidden"], false);
    assert_eq!(el(&stopped, "stopped-status")["hidden"], false);
    assert_eq!(el(&stopped, "emergency-stop")["disabled"], false);
    assert_eq!(
        text(&stopped, "ai-summary"),
        "Emergency stop is active. The AI cannot do anything until you resume operations."
    );
    let resumed = lab.click("resume-operations");
    assert_eq!(
        Lab::posted(&resumed).last().unwrap(),
        &json!({"type": "resumeOperations"})
    );
    assert_eq!(el(&resumed, "resume-operations")["hidden"], true);
    assert_eq!(el(&resumed, "stopped-status")["hidden"], true);

    // An untrusted workspace: workspace settings lock, user settings and the
    // emergency stop do not, and a message that still arrives is refused.
    let writes = lab.writes().len();
    lab.peer.shim.trusted = false;
    let untrusted = lab.host_changes("trust", &[]);
    for id in [
        "enabled",
        "origin-input",
        "origin-add",
        "operation-mode",
        "allow-all-browser-origins",
    ] {
        assert_eq!(el(&untrusted, id)["disabled"], true, "{id}");
    }
    assert_eq!(el(&untrusted, "auto-update")["disabled"], false);
    assert_eq!(el(&untrusted, "emergency-stop")["disabled"], false);
    assert_eq!(
        text(&untrusted, "enabled-hint"),
        "Open a trusted workspace to change this."
    );
    assert!(
        text(&untrusted, "ai-summary")
            .starts_with("MCP is unavailable until a trusted folder is open")
    );
    lab.peer.notify(
        "panel.message",
        json!({"message": {"type": "setEnabled", "enabled": false}}),
    );
    lab.peer.notify(
        "panel.message",
        json!({"message": {"type": "addBrowserOrigin", "origin": "https://late.example"}}),
    );
    let refused = lab.sync();
    assert_eq!(
        lab.writes().len(),
        writes,
        "an untrusted window writes no workspace setting"
    );
    assert_eq!(
        text(&refused, "enabled-error"),
        "Open a trusted folder to save workspace settings."
    );
    assert_eq!(
        text(&refused, "origins-error"),
        "Open a trusted workspace to save origins."
    );
    assert_eq!(el(&refused, "enabled")["checked"], true);
    // A user setting still saves (its group is collapsed, so the message is
    // sent as the script would send it).
    lab.peer.notify(
        "panel.message",
        json!({"message": {"type": "setAutoUpdate", "enabled": true}}),
    );
    let user = lab.sync();
    assert_eq!(
        lab.writes().last().unwrap(),
        &("autoUpdate".to_owned(), json!(true), "global".to_owned())
    );
    assert_eq!(el(&user, "auto-update")["checked"], true);
    assert!(
        lab.asked("state.update")
            .iter()
            .all(|update| update["key"] == DEFAULTS_STATE)
    );
}
