//! A session that a top-level navigation moves to another origin (`cross_origin`).
//! Real Chromium; set ADL_TEST_CHROMIUM. The origins are loopback ports: cookies ignore the port,
//! so anything that carried a cookie from one site to the other would show.
//!
//! Ported from the previous server's tests/browser-cross-origin-redirect.test.ts,
//! tests/browser-navigation.test.ts and tests/default-access-browser.test.ts, with the native
//! rule that a normal session keeps no cookies.

use adl_chromium_driver::warnings::Warning;
use adl_chromium_driver::{BrowserLaunch, BrowserOptions, Chromium, DriverError};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

type Answer = (&'static str, String, String);

/// One loopback site. `serve` maps a request path to status, extra header lines and an HTML body.
struct Site {
    origin: String,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn open(serve: impl Fn(&str) -> Answer + Send + 'static) -> Self {
        Self::open_at(Ipv4Addr::LOCALHOST.into(), serve).unwrap()
    }

    fn open_at(address: IpAddr, serve: impl Fn(&str) -> Answer + Send + 'static) -> Option<Self> {
        let listener = TcpListener::bind((address, 0)).ok()?;
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (flag, seen) = (Arc::clone(&stop), Arc::clone(&requests));
        let join = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                let mut reader = BufReader::new(&socket);
                let mut first = String::new();
                if !matches!(reader.read_line(&mut first), Ok(n) if n != 0) {
                    continue;
                }
                let mut cookie = String::new();
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(n) if n > 2 => {}
                        _ => break,
                    }
                    if line.to_ascii_lowercase().starts_with("cookie:") {
                        cookie = line.trim_end().to_owned();
                    }
                }
                let mut parts = first.split_whitespace();
                let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                // The request line, and the Cookie header if any request ever carried one.
                seen.lock().unwrap().push(format!("{method} {path}{cookie}"));
                let (status, headers, body) = if method == "GET" {
                    serve(path)
                } else {
                    ("200 OK", String::new(), "saved".to_owned())
                };
                let mut socket = &socket;
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Some(Self { origin, stop, requests, join: Some(join) })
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
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn page(title: &str, body: &str) -> Answer {
    (
        "200 OK",
        "Set-Cookie: server=1; Path=/\r\n".to_owned(),
        format!(
            r#"<!doctype html><title>{title}</title><link rel="icon" href="data:,"><h1>{title}</h1>{body}
<p id="jar"></p><script>
  document.querySelector('#jar').textContent = 'cookies=[' + document.cookie + ']';
  // The start page stays without a script cookie: a write that would carry one is never held.
  if (location.pathname !== '/') document.cookie = 'script=' + location.port + '; Path=/';
</script>"#
        ),
    )
}

fn redirect(to: &str) -> Answer {
    ("302 Found", format!("Location: {to}\r\nSet-Cookie: hop=1; Path=/\r\n"), String::new())
}

/// A destination that only ever answers with a plain page.
fn plain(name: &'static str) -> Site {
    plain_at(name, Ipv4Addr::LOCALHOST.into()).unwrap()
}

fn plain_at(name: &'static str, address: IpAddr) -> Option<Site> {
    Site::open_at(address, move |path| {
        page(&format!("{name} {path}"), r#"<button type="button">Local</button>"#)
    })
}

/// A destination on another site (`[::1]`), so that Chromium changes the renderer process; on a
/// machine without IPv6 loopback it is another port of 127.0.0.1.
fn another_site(name: &'static str) -> Site {
    plain_at(name, Ipv6Addr::LOCALHOST.into()).unwrap_or_else(|| plain(name))
}

/// The site a session starts on: links and redirects to `other` and `third`.
fn start(other: &Site, third: &Site) -> Site {
    let (other, third) = (other.origin.clone(), third.origin.clone());
    Site::open(move |path| match path {
        "/to-other" => redirect(&format!("{other}/landing?token=do-not-report")),
        "/to-third" => redirect(&format!("{third}/private/path?token=do-not-report")),
        "/chain" => redirect("/to-other"),
        _ => page(
            &format!("Site {path}"),
            &format!(
                r#"<a href="{other}/linked">Other site</a><a href="/local">Local page</a>
<img alt="" src="{other}/pixel.png">
<label for="note">Note</label><input id="note" type="text">
<script>
  document.querySelector('#note').addEventListener('input', event => fetch('/autosave', {{method: 'POST',
    headers: {{'Content-Type': 'application/json'}}, body: JSON.stringify({{note: event.target.value}})}}).catch(() => {{}}));
</script>"#
            ),
        ),
    })
}

fn open(site: &Site, launch: BrowserLaunch) -> Chromium {
    let executable = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    let options = BrowserOptions {
        allowed_origins: vec![site.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    Chromium::open_scoped_with_launch(
        &executable,
        &format!("{}/", site.origin),
        &options,
        launch,
        &AtomicBool::new(false),
    )
    .unwrap()
}

fn reach(origins: &[&Site], direct: bool) -> BrowserLaunch {
    BrowserLaunch {
        navigation_origins: origins.iter().map(|site| site.origin.clone()).collect(),
        direct_navigation: direct,
        ..BrowserLaunch::default()
    }
}

fn text(browser: &mut Chromium) -> String {
    browser.snapshot_with_cancel(&AtomicBool::new(false)).unwrap().text
}

fn wait_for_text(browser: &mut Chromium, expected: &str) -> String {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let seen = text(browser);
        if seen.contains(expected) {
            return seen;
        }
        assert!(Instant::now() < until, "{expected:?} did not render: {seen}");
        thread::sleep(Duration::from_millis(40));
    }
}

fn reference(browser: &mut Chromium, label: &str) -> Option<String> {
    browser
        .observe_semantics_with_cancel(&AtomicBool::new(false))
        .unwrap()
        .elements
        .into_iter()
        .find(|element| element.label == label)
        .map(|element| element.reference)
}

fn no_cookie_reached(sites: &[&Site]) {
    for site in sites {
        let seen = site.seen();
        assert!(
            seen.iter().all(|line| !line.to_ascii_lowercase().contains("cookie:")),
            "a request carried a cookie: {seen:?}"
        );
    }
}

fn only_origins(list: &[Warning]) {
    for warning in list {
        let origin = warning.origin.as_deref().unwrap_or("");
        assert_eq!(origin.matches('/').count(), 2, "an origin has no path: {warning:?}");
        assert!(!format!("{warning:?}").contains("do-not-report"), "{warning:?}");
        assert!(!format!("{warning:?}").contains("private"), "{warning:?}");
    }
}

// default-access-browser.test.ts: "broad read-only navigation crosses origins without granting
// writes or physical input"; browser-cross-origin-redirect.test.ts: "the grants of a target do not
// follow the session to the provider".
#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_direct_navigation_moves_the_binding_and_carries_nothing_across() {
    let (other, third) = (plain("Other"), plain("Third"));
    let site = start(&other, &third);
    let cancel = AtomicBool::new(false);
    let mut browser = open(
        &site,
        BrowserLaunch { any_navigation_origin: true, direct_navigation: true, ..BrowserLaunch::default() },
    );
    assert_eq!(browser.document_origin().as_deref(), Some(site.origin.as_str()));
    assert!(!browser.take_origin_change());
    // Bound to the first site: the other site's image is not a subresource of this document.
    wait_for_text(&mut browser, "cookies=[]");
    assert_eq!(other.hits("/pixel.png"), 0);
    let refused = browser.take_warnings(8, 1536);
    assert!(
        refused.iter().any(|warning| warning.code == "origin_not_allowed"
            && warning.origin.as_deref() == Some(other.origin.as_str())),
        "{refused:?}"
    );

    // A script of the first site stores a cookie; within the origin it stays in the browser.
    browser.navigate_with_cancel(&format!("{}/first", site.origin), &cancel).unwrap();
    browser.navigate_with_cancel(&format!("{}/second", site.origin), &cancel).unwrap();
    assert!(wait_for_text(&mut browser, "Site /second").contains("cookies=[script="));
    assert!(!browser.take_origin_change());
    assert!(browser.admits_navigation(&format!("{}/page", other.origin)));
    assert!(!browser.admits_navigation("http://10.0.0.1/"));
    assert!(!browser.admits_navigation("http://169.254.169.254/latest"));
    browser.navigate_with_cancel(&format!("{}/page", other.origin), &cancel).unwrap();
    assert_eq!(browser.document_origin().as_deref(), Some(other.origin.as_str()));
    assert_eq!(browser.document_url(), Some(format!("{}/page", other.origin).as_str()));
    assert!(browser.take_origin_change());
    assert!(!browser.take_origin_change());
    // Neither the server's cookie nor the one the first document's script stored came along
    // (both sites are 127.0.0.1: a kept cookie would be visible here and sent there).
    assert!(wait_for_text(&mut browser, "Other /page").contains("cookies=[]"));
    no_cookie_reached(&[&site, &other]);

    // The element rules of the origin it left do not apply: every element action is denied until
    // the caller binds the rules of the new origin.
    let local = reference(&mut browser, "Local").unwrap();
    assert_eq!(
        browser.click_observed_with_guard(&local, &cancel, &|| true),
        Err(DriverError::SelectorDenied)
    );
    browser.navigate_with_cancel(&format!("{}/again", other.origin), &cancel).unwrap();
    assert!(!browser.take_origin_change());
    browser.rebind_selector_controls(None).unwrap();
    let local = reference(&mut browser, "Local").unwrap();
    browser.click_observed_with_guard(&local, &cancel, &|| true).unwrap();

    // The session is bound to the new origin: the first site is no longer one of its own.
    browser.navigate_with_cancel(&format!("{}/home", site.origin), &cancel).unwrap();
    assert!(browser.take_origin_change());
    browser.rebind_selector_controls(None).unwrap();
    assert!(wait_for_text(&mut browser, "Site /home").contains("cookies=[]"));
    // back returns across the origins, as one history traversal.
    browser.back_with_guard(&cancel, &|| true).unwrap();
    assert_eq!(browser.document_origin().as_deref(), Some(other.origin.as_str()));
    assert!(browser.take_origin_change());
    wait_for_text(&mut browser, "Other /again");
    no_cookie_reached(&[&site, &other, &third]);
    assert!(third.seen().is_empty());
}

// browser-cross-origin-redirect.test.ts: "a sign-in through a granted provider goes there and
// back", "a redirect to an origin nobody granted stops at the boundary", "links and navigate still
// cannot open a granted origin by themselves", "from the provider the session may return, and
// nowhere new".
#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_redirect_reaches_a_listed_origin_and_nothing_else_does() {
    let (other, third) = (plain("Other"), plain("Third"));
    let site = start(&other, &third);
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, reach(&[&other], false));

    // A listed origin is not opened by navigate or by a link: only a server redirect leads there.
    assert!(!browser.admits_navigation(&format!("{}/page", other.origin)));
    assert_eq!(
        browser.navigate_with_cancel(&format!("{}/page", other.origin), &cancel),
        Err(DriverError::Denied)
    );
    assert!(other.seen().is_empty());
    browser.navigate_with_cancel(&format!("{}/", site.origin), &cancel).unwrap();
    assert!(reference(&mut browser, "Local page").is_some());
    assert!(reference(&mut browser, "Other site").is_none(), "a link that cannot be followed is not offered");

    // A redirect to an origin nobody listed stops at the boundary and names only that origin.
    assert_eq!(
        browser.navigate_with_cancel(&format!("{}/to-third", site.origin), &cancel),
        Err(DriverError::Denied)
    );
    assert!(third.seen().is_empty(), "nothing reached it");
    assert_eq!(browser.document_origin(), None);
    assert!(!browser.take_origin_change());
    let refused = browser.take_warnings(8, 1536);
    assert!(
        refused.iter().any(|warning| warning.code == "redirect_origin_not_allowed"
            && warning.origin.as_deref() == Some(third.origin.as_str())
            && warning.resource_type == Some("document")),
        "{refused:?}"
    );
    only_origins(&refused);

    // The redirect chain to the listed origin is followed, each hop on its own.
    browser.navigate_with_cancel(&format!("{}/chain", site.origin), &cancel).unwrap();
    assert_eq!(
        browser.document_url(),
        Some(format!("{}/landing?token=do-not-report", other.origin).as_str())
    );
    assert!(browser.take_origin_change());
    browser.rebind_selector_controls(None).unwrap();
    assert!(wait_for_text(&mut browser, "Other /landing").contains("cookies=[]"));
    assert_eq!((site.hits("/chain"), site.hits("/to-other"), other.hits("/landing?token=do-not-report")), (1, 1, 1));
    only_origins(&browser.take_warnings(8, 1536));

    // From there the session may return to where it was, and go nowhere new.
    assert_eq!(
        browser.navigate_with_cancel(&format!("{}/page", third.origin), &cancel),
        Err(DriverError::Denied)
    );
    assert_eq!(browser.document_origin().as_deref(), Some(other.origin.as_str()));
    browser.navigate_with_cancel(&format!("{}/again", site.origin), &cancel).unwrap();
    assert!(browser.take_origin_change());
    assert!(wait_for_text(&mut browser, "Site /again").contains("cookies=[]"));
    assert!(third.seen().is_empty());
    no_cookie_reached(&[&site, &other]);
}

// The rule before this change, kept for a session without a navigation reach, and for a launch
// whose privileges belong to one origin whatever reach it asks for.
#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_session_without_reach_stays_on_its_origin() {
    let (other, third) = (plain("Other"), plain("Third"));
    let site = start(&other, &third);
    let cancel = AtomicBool::new(false);
    let trusted = BrowserLaunch { trusted_click: true, ..reach(&[&other], true) };
    for launch in [BrowserLaunch::default(), trusted] {
        let mut browser = open(&site, launch);
        assert!(!browser.admits_navigation(&format!("{}/page", other.origin)));
        assert_eq!(
            browser.navigate_with_cancel(&format!("{}/page", other.origin), &cancel),
            Err(DriverError::Denied)
        );
        assert_eq!(
            browser.navigate_with_cancel(&format!("{}/to-other", site.origin), &cancel),
            Err(DriverError::Denied)
        );
        assert!(!browser.take_origin_change());
        browser.navigate_with_cancel(&format!("{}/", site.origin), &cancel).unwrap();
        assert!(reference(&mut browser, "Other site").is_none());
    }
    assert!(other.seen().is_empty(), "{:?}", other.seen());
}

// A guarded launch grants hover and keys by tier, not to one origin: it keeps its navigation
// reach, and the document it lands on is guarded like the first one.
#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_guarded_session_keeps_its_reach_and_guards_the_origin_it_moves_to() {
    let (other, third) = (another_site("Other"), plain("Third"));
    let site = start(&other, &third);
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, BrowserLaunch { guarded_input: true, ..reach(&[&other], true) });
    let link = reference(&mut browser, "Other site").expect("a reachable link is offered");
    browser
        .hover_observed_with_policy_guard(&link, &cancel, &|_, target| target.is_some(), &|| true)
        .unwrap();

    browser.navigate_with_cancel(&format!("{}/moved", other.origin), &cancel).unwrap();
    assert!(browser.take_origin_change());
    assert_eq!(browser.document_origin().as_deref(), Some(other.origin.as_str()));
    wait_for_text(&mut browser, "Other /moved");
    // Until the caller has bound the policy of the new origin, no element action is offered there.
    let local = reference(&mut browser, "Local").unwrap();
    assert_eq!(
        browser.hover_observed_with_guard(&local, &cancel, &|_| true, &|| true),
        Err(DriverError::Unsupported)
    );
    browser.navigate_with_cancel(&format!("{}/bound", other.origin), &cancel).unwrap();
    browser.rebind_selector_controls(None).unwrap();
    let local = reference(&mut browser, "Local").unwrap();
    browser.hover_observed_with_guard(&local, &cancel, &|_| true, &|| true).unwrap();
    // A click stays a DOM click on the new origin as well.
    let local = reference(&mut browser, "Local").unwrap();
    browser.click_observed_with_guard(&local, &cancel, &|| true).unwrap();
    assert!(third.seen().is_empty());
    no_cookie_reached(&[&site, &other]);
}

// browser-navigation.test.ts (follow a link, then use the destination), across origins.
#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_followed_link_crosses_only_with_direct_reach_and_ends_a_held_write() {
    let (other, third) = (another_site("Other"), plain("Third"));
    let site = start(&other, &third);
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, reach(&[&other], true));

    // An action's own write is held for approval on the first site.
    let note = reference(&mut browser, "Note").unwrap();
    let held = browser
        .fill_observed_for_page_write(&note, "milk", &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the input handler's write was captured");
    assert!(browser.holds_page_write(&held.binding));

    let link = reference(&mut browser, "Other site").expect("a reachable link is offered");
    browser.navigate_target_with_guard(&link, &cancel, &|| true).unwrap();
    assert_eq!(browser.document_url(), Some(format!("{}/linked", other.origin).as_str()));
    assert!(browser.take_origin_change());

    // The held write ended with the origin it belonged to: it is never sent, to either site.
    assert!(!browser.holds_page_write(&held.binding));
    assert_eq!(
        browser.submit_page_write_with_guard(held.binding, &cancel, Instant::now() + Duration::from_secs(5), &|| true),
        Err(DriverError::Stale)
    );
    assert!(wait_for_text(&mut browser, "Other /linked").contains("cookies=[]"));
    assert_eq!(site.hits("/autosave") + other.hits("/autosave"), 0);
    assert!(site.seen().iter().chain(&other.seen()).all(|line| line.starts_with("GET ")));
    no_cookie_reached(&[&site, &other]);
    assert!(third.seen().is_empty());
}
