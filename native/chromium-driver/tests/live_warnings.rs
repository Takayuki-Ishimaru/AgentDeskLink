//! What the request mediator refuses is recorded, origin-only and once, and the reason a navigation
//! failed is known. Real Chromium; set ADL_TEST_CHROMIUM.

use adl_chromium_driver::warnings::{self, Warning};
use adl_chromium_driver::{
    BrowserLaunch, BrowserLaunchMode, BrowserOptions, BrowserProxy, Chromium, DriverError,
    ScrollDirection,
};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PAGE: &str = r##"<!doctype html><title>Refusal fixture</title><link rel="icon" href="data:,">
<img alt="" src="http://127.0.0.1:9/secret/path.png?token=do-not-report">
<button id="plain" type="button">Save plain</button>
<button id="twice" type="button">Save twice</button>
<button id="across" type="button">Save across</button>
<button id="asset" type="button">Load asset</button>
<p id="outcome">ready</p>
<script>
  const outcome = document.querySelector('#outcome');
  const post = (url, init = {}) => fetch(url, {method: 'POST', headers: {'Content-Type': 'application/json'},
    body: '{"note":"x"}', ...init}).then(() => { outcome.textContent = 'sent'; },
    () => { outcome.textContent = 'refused'; });
  document.querySelector('#plain').onclick = () => post('/save?secret=do-not-report');
  document.querySelector('#twice').onclick = () => { post('/save'); post('/save'); };
  document.querySelector('#across').onclick = () =>
    post('http://127.0.0.1:9/elsewhere/path?secret=do-not-report', {headers: {'Content-Type': 'text/plain'}, body: 'x', mode: 'no-cors'});
  document.querySelector('#asset').onclick = () => {
    const image = new Image();
    image.src = '/pixel.png?secret=do-not-report';
    document.body.append(image);
    setTimeout(() => { outcome.textContent = 'asset requested'; }, 50);
  };
  fetch('/background?secret=do-not-report', {method: 'POST', body: 'x'}).catch(() => {});
</script>"##;

const SHORT: &str = "<!doctype html><title>Short page</title><link rel=\"icon\" href=\"data:,\"><p>Everything fits.</p>";

struct Site {
    origin: String,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn open() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (flag, seen) = (Arc::clone(&stop), Arc::clone(&requests));
        let join = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((mut socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let first = head.lines().next().unwrap_or_default().to_owned();
                seen.lock().unwrap().push(first.clone());
                let (status, kind, body): (&str, &str, &str) = if first.starts_with("GET /page ") {
                    ("200 OK", "text/html; charset=utf-8", PAGE)
                } else if first.starts_with("GET /short ") {
                    ("200 OK", "text/html; charset=utf-8", SHORT)
                } else if first.starts_with("GET /empty ") {
                    ("204 No Content", "text/html", "")
                } else {
                    ("404 Not Found", "text/plain", "Unmanaged request")
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            origin,
            stop,
            requests,
            join: Some(join),
        }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn executable() -> PathBuf {
    PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"))
}

fn options(site: &Site) -> BrowserOptions {
    BrowserOptions {
        allowed_origins: vec![site.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    }
}

fn open(site: &Site, path: &str) -> Chromium {
    Chromium::open_scoped_with_cancel(
        &executable(),
        &format!("{}{path}", site.origin),
        &options(site),
        &AtomicBool::new(false),
    )
    .unwrap()
}

/// Polls the page (which also lets the mediator serve late requests) until `done` holds for what was
/// collected, and returns everything collected.
fn collect_until(
    browser: &mut Chromium,
    mut collected: Vec<Warning>,
    done: impl Fn(&[Warning]) -> bool,
) -> Vec<Warning> {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        collected.extend(browser.take_warnings(64, 1 << 20));
        if done(&collected) {
            return collected;
        }
        assert!(Instant::now() < until, "not recorded in time: {collected:?}");
        browser.snapshot().expect("read the live fixture");
        thread::sleep(Duration::from_millis(40));
    }
}

fn find<'a>(all: &'a [Warning], code: &str) -> Option<&'a Warning> {
    all.iter().find(|warning| warning.code == code)
}

fn click(browser: &mut Chromium, label: &str, hold: bool) {
    let reference = browser
        .observe_semantics_with_cancel(&AtomicBool::new(false))
        .unwrap()
        .elements
        .into_iter()
        .find(|element| element.label == label)
        .unwrap_or_else(|| panic!("no {label}"))
        .reference;
    let cancel = AtomicBool::new(false);
    if hold {
        browser
            .click_observed_for_page_write(&reference, &cancel, &|_| true, &|| true)
            .unwrap();
    } else {
        browser
            .click_observed_with_guard(&reference, &cancel, &|| true)
            .unwrap();
    }
}

fn outcome(browser: &mut Chromium, text: &str) {
    let until = Instant::now() + Duration::from_secs(8);
    while !browser.snapshot().unwrap().text.contains(text) {
        assert!(Instant::now() < until, "fixture never showed {text:?}");
        thread::sleep(Duration::from_millis(40));
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn refusals_keep_only_origins_and_are_delivered_once() {
    let site = Site::open();
    let mut browser = open(&site, "/page");
    let all = collect_until(&mut browser, Vec::new(), |all| {
        find(all, warnings::ORIGIN_NOT_ALLOWED).is_some()
            && find(all, warnings::BACKGROUND_WRITE_BLOCKED).is_some()
    });
    let asset = find(&all, warnings::ORIGIN_NOT_ALLOWED).unwrap();
    assert_eq!(asset.origin.as_deref(), Some("http://127.0.0.1:9"));
    assert_eq!(asset.resource_type, Some("image"));
    assert_eq!(asset.method, Some("GET"));
    assert!(!asset.is_action_block());
    let background = find(&all, warnings::BACKGROUND_WRITE_BLOCKED).unwrap();
    assert_eq!(background.origin.as_deref(), Some(site.origin.as_str()));
    assert!(background.is_write_block() && background.is_action_block());
    let printed = format!("{all:?}");
    for private in ["do-not-report", "secret", "/background", "path.png"] {
        assert!(!printed.contains(private), "{private} leaked: {printed}");
    }
    // Delivered once: nothing of it is left, and nothing is made up.
    assert!(browser.take_warnings(64, 1 << 20).is_empty());
    assert!(site.requests.lock().unwrap().iter().all(|row| !row.starts_with("POST ")));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn a_blocked_write_during_an_action_belongs_to_that_action() {
    let site = Site::open();
    let mut browser = open(&site, "/page");
    collect_until(&mut browser, Vec::new(), |all| {
        find(all, warnings::BACKGROUND_WRITE_BLOCKED).is_some()
    });
    browser.begin_warning_window();
    click(&mut browser, "Save plain", false);
    outcome(&mut browser, "refused");
    let window = browser.end_warning_window(false);
    let write = find(&window, warnings::METHOD_REQUIRES_APPROVAL)
        .unwrap_or_else(|| panic!("the action's write was not recorded: {window:?}"));
    assert_eq!(write.origin.as_deref(), Some(site.origin.as_str()));
    // Chromium's Fetch domain names a fetch() call an XHR.
    assert!(matches!(write.resource_type, Some("xhr" | "fetch")), "{write:?}");
    assert_eq!(write.method, Some("POST"));
    assert_eq!(write.count, 1);
    assert!(!format!("{window:?}").contains("do-not-report"));
    // The action took what it caused; the next observation has nothing to add.
    assert!(browser.take_warnings(64, 1 << 20).is_empty());
    // A failed action hands its blocks to the next observation instead.
    browser.begin_warning_window();
    click(&mut browser, "Save plain", false);
    outcome(&mut browser, "refused");
    assert!(browser.end_warning_window(true).is_empty());
    let later = collect_until(&mut browser, Vec::new(), |all| {
        find(all, warnings::METHOD_REQUIRES_APPROVAL).is_some()
    });
    assert_eq!(later.len(), 1);
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn writes_that_cannot_be_held_are_refused_as_not_approvable() {
    let site = Site::open();
    let mut browser = open(&site, "/page");
    collect_until(&mut browser, Vec::new(), |all| {
        find(all, warnings::BACKGROUND_WRITE_BLOCKED).is_some()
    });
    // Two writes from one action: neither is held.
    browser.begin_warning_window();
    click(&mut browser, "Save twice", true);
    let twice = collect_window(&mut browser);
    let refused = find(&twice, warnings::REQUEST_NOT_APPROVABLE)
        .unwrap_or_else(|| panic!("two writes were not refused as not approvable: {twice:?}"));
    assert!(refused.is_write_block());
    // A write to another origin is refused whole, naming only that origin.
    browser.begin_warning_window();
    click(&mut browser, "Save across", true);
    let across = collect_window(&mut browser);
    let refused = across
        .iter()
        .find(|warning| warning.origin.as_deref() == Some("http://127.0.0.1:9"))
        .unwrap_or_else(|| panic!("the cross-origin write was not recorded: {across:?}"));
    assert_eq!(refused.code, warnings::REQUEST_NOT_APPROVABLE);
    assert_eq!(refused.method, Some("POST"));
    assert!(!format!("{across:?}").contains("do-not-report"));
    assert!(site.requests.lock().unwrap().iter().all(|row| !row.starts_with("POST ")));
}

/// The window's content after the page had time to react to the click.
fn collect_window(browser: &mut Chromium) -> Vec<Warning> {
    for _ in 0..10 {
        browser.snapshot().expect("read the live fixture");
        thread::sleep(Duration::from_millis(60));
    }
    browser.end_warning_window(false)
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn assets_requested_after_an_interaction_are_reported_as_contained() {
    let site = Site::open();
    let mut browser = open(&site, "/page");
    collect_until(&mut browser, Vec::new(), |all| {
        find(all, warnings::BACKGROUND_WRITE_BLOCKED).is_some()
    });
    browser.begin_warning_window();
    click(&mut browser, "Load asset", false);
    outcome(&mut browser, "asset requested");
    let window = collect_window(&mut browser);
    let contained = find(&window, warnings::CONTAINED_REQUEST_BLOCKED)
        .unwrap_or_else(|| panic!("the contained request was not recorded: {window:?}"));
    assert_eq!(contained.resource_type, Some("image"));
    assert!(!contained.is_action_block());
    assert!(!format!("{window:?}").contains("do-not-report"));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn a_navigation_without_content_keeps_the_document_and_says_so_once() {
    let site = Site::open();
    let mut browser = open(&site, "/page");
    collect_until(&mut browser, Vec::new(), |all| {
        find(all, warnings::BACKGROUND_WRITE_BLOCKED).is_some()
    });
    let cancel = AtomicBool::new(false);
    let before = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let page = browser.snapshot().unwrap().url;
    assert!(page.ends_with("/page"));
    warnings::clear_failure_reason();
    browser.begin_warning_window();
    browser
        .navigate(&format!("{}/empty", site.origin))
        .expect("an answer without content is not a failure");
    let window = browser.end_warning_window(false);
    let notices: Vec<_> = window.iter().filter(|warning| warning.code == warnings::NO_CONTENT).collect();
    assert_eq!(notices.len(), 1, "{window:?}");
    assert_eq!(notices[0].count, 1);
    assert_eq!(notices[0].message, Some(warnings::NO_CONTENT_NOTICE));
    // No failure reason is left behind; the document and its references are the ones before.
    assert_eq!(warnings::take_failure_reason(), None);
    assert_eq!(browser.snapshot().unwrap().url, page);
    let after = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let references = |snapshot: &adl_chromium_driver::SemanticSnapshot| {
        snapshot.elements.iter().map(|element| element.reference.clone()).collect::<Vec<_>>()
    };
    assert_eq!(references(&before), references(&after));
    assert!(site.requests.lock().unwrap().iter().any(|row| row.starts_with("GET /empty ")));
    // Another navigation commits as usual and carries no such notice.
    browser.begin_warning_window();
    browser.navigate(&format!("{}/short", site.origin)).unwrap();
    let window = browser.end_warning_window(false);
    assert!(find(&window, warnings::NO_CONTENT).is_none(), "{window:?}");
    assert!(browser.snapshot().unwrap().url.ends_with("/short"));
    assert!(find(&browser.take_warnings(64, 1 << 20), warnings::NO_CONTENT).is_none());
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn a_page_that_fits_the_viewport_is_not_scrollable() {
    let site = Site::open();
    let mut browser = open(&site, "/short");
    warnings::clear_failure_reason();
    let cancel = AtomicBool::new(false);
    assert_eq!(
        browser.scroll_page_with_guard(ScrollDirection::Down, &cancel, &|| true),
        Err(DriverError::Unsupported)
    );
    assert_eq!(warnings::take_failure_reason(), Some(warnings::NOT_SCROLLABLE));
}

fn listen(handler: impl Fn(TcpStream) + Send + 'static) -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let origin = listener.local_addr().unwrap().to_string();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    thread::spawn(move || {
        while !flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    handler(socket);
                }
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    (origin, stop)
}

fn open_failing(url: &str, launch: BrowserLaunch) -> (DriverError, Option<&'static str>) {
    let address = url.split("//").nth(1).unwrap().split('/').next().unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![format!("{}//{address}", url.split("//").next().unwrap())],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: false,
    };
    warnings::clear_failure_reason();
    let error = Chromium::open_scoped_with_launch(
        &executable(),
        url,
        &options,
        launch,
        &AtomicBool::new(false),
    )
    .err()
    .expect("the open must fail");
    (error, warnings::take_failure_reason())
}

fn launch(proxy: Option<BrowserProxy>) -> BrowserLaunch {
    BrowserLaunch {
        mode: BrowserLaunchMode::Headless,
        proxy,
        ..BrowserLaunch::default()
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn transport_tls_and_proxy_failures_name_their_reason() {
    // A server that answers a TLS hello with plain text is a failed handshake.
    let (plain, stop_plain) = listen(|mut socket| {
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut hello = [0; 512];
        let _ = socket.read(&mut hello);
        let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
    });
    let (error, reason) = open_failing(&format!("https://{plain}/"), launch(None));
    assert_eq!((error, reason), (DriverError::Transport, Some(warnings::TLS_HANDSHAKE_FAILED)));
    stop_plain.store(true, Ordering::Release);

    // A server that hangs up before it answers is a transport failure.
    let (closing, stop_closing) = listen(|socket| drop(socket));
    let (error, reason) = open_failing(&format!("http://{closing}/"), launch(None));
    assert_eq!((error, reason), (DriverError::Transport, Some(warnings::TRANSPORT_FAILURE)));
    stop_closing.store(true, Ordering::Release);

    // A proxy nobody listens on.
    let unused = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let dead = unused.local_addr().unwrap();
    drop(unused);
    let proxy = BrowserProxy::parse(&format!("http://{dead}"), false).unwrap();
    let (error, reason) = open_failing("http://127.0.0.1:1/", launch(Some(proxy)));
    assert_eq!((error, reason), (DriverError::Transport, Some(warnings::PROXY_UNREACHABLE)));

    // A proxy that refuses the tunnel.
    let (refusing, stop_refusing) = listen(|mut socket| {
        socket
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut connect = [0; 512];
        let _ = socket.read(&mut connect);
        let _ = socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
    });
    let proxy = BrowserProxy::parse(&format!("http://{refusing}"), false).unwrap();
    let (error, reason) = open_failing("https://127.0.0.1:1/", launch(Some(proxy)));
    assert_eq!((error, reason), (DriverError::Denied, Some(warnings::PROXY_CONNECT_REFUSED)));
    stop_refusing.store(true, Ordering::Release);
}
