//! Captured fill/check/select writes, held form submissions (by a click, by Enter in a field, by a
//! script in the click handler) and contained clicks (`action_hold`). Real Chromium; set
//! ADL_TEST_CHROMIUM.

use adl_chromium_driver::warnings::{self, Warning};
use adl_chromium_driver::{BrowserLaunch, BrowserOptions, Chromium, DriverError, PressKey};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PAGE: &str = r##"<!doctype html><title>Hold fixture</title><link rel="icon" href="data:,">
<style>body{margin:0;display:flex;flex-wrap:wrap;align-items:flex-start;gap:2px 4px;font:10px sans-serif}form,ul{display:contents}li{display:inline}p{margin:0;flex-basis:100%}input,select,button{font:10px sans-serif;padding:0 2px;margin:0;max-width:80px}</style>
<label for="note">Note</label><input id="note" type="text">
<label for="later">Later note</label><input id="later" type="text">
<label for="done">Done</label><input id="done" type="checkbox">
<label for="size">Size</label><select id="size"><option value="s">Small</option><option value="l">Large</option></select>
<ul><li id="milk">Milk <button type="button" id="local">Delete Milk</button></li></ul>
<button type="button" id="leave">Delete and leave</button>
<button type="button" id="read">Delete by read</button>
<button type="button" id="leavelater">Delete and leave later</button>
<button type="button" id="plain">Plain</button>
<button type="button" id="save">Save record</button>
<form id="post" method="post" action="/save-form"><input type="hidden" name="title" value="t &amp; u">
  <button name="op" value="go">Save form</button></form>
<form id="handled" method="post" action="/never"><input type="hidden" name="a" value="b"><button>Add item</button></form>
<form id="multi" method="post" action="/upload" enctype="multipart/form-data"><input type="hidden" name="a" value="b"><button>Store file</button></form>
<form id="query" method="get" action="/apply"><input type="hidden" name="a" value="b"><button>Apply view</button></form>
<form id="timed" method="post" action="/timed"><input type="hidden" name="a" value="b"></form>
<button type="button" id="timer">Queue form</button>
<form id="entered" method="post" action="/enter-form"><label for="title">Title</label><input id="title" name="title" type="text" value="t &amp; u">
  <input name="note" type="hidden" value="n"><button name="op" value="go">Enter save</button><button name="op" value="two">Second save</button></form>
<form id="search" method="get" action="/search?kept=no"><label for="q">Query</label><input id="q" name="q" type="text" value="a b">
  <button>Run search</button></form>
<form id="solo" method="post" action="/nobutton"><label for="only">Only field</label><input id="only" name="only" type="text"></form>
<form id="override" method="post" action="/override"><label for="ov">Override field</label><input id="ov" name="ov" type="text">
  <button formaction="/elsewhere">Override save</button></form>
<form id="off" method="post" action="/off"><label for="offield">Off field</label><input id="offield" name="offield" type="text">
  <button disabled>Disabled save</button><button>Later save</button></form>
<form id="danger" method="post" action="/danger"><label for="dg">Danger field</label><input id="dg" name="dg" type="text">
  <button>Delete account</button></form>
<form id="handledenter" method="post" action="/never-enter"><label for="he">Handled field</label><input id="he" name="he" type="text">
  <button>Handled save</button></form>
<form id="scripted" method="post" action="/script-form"><input type="hidden" name="s" value="1"><textarea name="t" hidden>l1
l2</textarea>
  <button type="button" id="viaSubmit">Script save</button><button type="button" id="viaRequest">Script request</button>
  <button type="button" id="viaLater">Script later</button><button type="button" id="viaTwin">Script twin</button>
  <button type="button" id="viaMicro">Script micro</button></form>
<form id="twin" method="post" action="/script-form"><input type="hidden" name="s" value="2"></form>
<form id="scriptget" method="get" action="/script-get"><input type="hidden" name="a" value="b c">
  <button type="button" id="viaGet">Script get</button></form>
<button type="button" data-focus="title">Focus title</button><button type="button" data-focus="q">Focus query</button>
<button type="button" data-focus="only">Focus only</button><button type="button" data-focus="ov">Focus override</button>
<button type="button" data-focus="offield">Focus off</button><button type="button" data-focus="dg">Focus danger</button>
<button type="button" data-focus="he">Focus handled</button>
<p id="keys">keys:</p>
<p id="outcome">ready</p>
<script>
  const outcome = document.querySelector('#outcome');
  const send = (url, body) => fetch(url, {method: 'POST', headers: {'Content-Type': 'application/json'}, body})
    .then(() => { outcome.textContent = 'sent'; }, () => { outcome.textContent = 'refused'; });
  document.querySelector('#note').addEventListener('input', event => send('/autosave', JSON.stringify({note: event.target.value})));
  document.querySelector('#later').addEventListener('input', event => setTimeout(() => send('/debounced', '{}'), 30));
  document.querySelector('#done').addEventListener('change', event => send('/done', JSON.stringify({done: event.target.checked})));
  document.querySelector('#size').addEventListener('change', event => send('/size', JSON.stringify({size: event.target.value})));
  document.querySelector('#local').onclick = () => { document.querySelector('#milk').remove(); outcome.textContent = 'deleted locally'; };
  document.querySelector('#leave').onclick = () => { location.href = '/gone'; };
  document.querySelector('#read').onclick = () => { fetch('/remove').catch(() => { outcome.textContent = 'read refused'; }); };
  document.querySelector('#leavelater').onclick = () => { setTimeout(() => { location.href = '/left'; }, 900); };
  document.querySelector('#plain').onclick = () => { outcome.textContent = 'plain clicked'; send('/second', '{}'); };
  document.querySelector('#save').onclick = () => send('/save', '{"note":"x"}');
  document.querySelector('#handled').addEventListener('submit', event => { event.preventDefault(); outcome.textContent = 'added in page'; });
  document.querySelector('#timer').onclick = () => { setTimeout(() => document.querySelector('#timed').submit(), 700); };
  document.querySelector('#handledenter').addEventListener('submit', event => { event.preventDefault(); outcome.textContent = 'entered in page'; });
  document.querySelectorAll('[data-focus]').forEach(button => { button.onclick = () => document.getElementById(button.dataset.focus).focus(); });
  document.querySelectorAll('input[type=text]').forEach(input => input.addEventListener('keydown', event => { document.querySelector('#keys').textContent += ' ' + input.id + ':' + event.key; }));
  const scripted = document.querySelector('#scripted');
  document.querySelector('#viaSubmit').onclick = () => scripted.submit();
  document.querySelector('#viaRequest').onclick = () => scripted.requestSubmit();
  document.querySelector('#viaLater').onclick = () => { setTimeout(() => scripted.submit(), 0); };
  document.querySelector('#viaTwin').onclick = () => document.querySelector('#twin').submit();
  document.querySelector('#viaMicro').onclick = () => { Promise.resolve().then(() => scripted.submit()); };
  document.querySelector('#viaGet').onclick = () => document.querySelector('#scriptget').submit();
</script>"##;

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
                let first = first.trim_end().to_owned();
                let mut length = 0;
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(n) if n > 2 => {}
                        _ => break,
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length.min(16 * 1024)];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let page = first.starts_with("GET /page ");
                if !page {
                    seen.lock().unwrap().push(if body.is_empty() {
                        first.clone()
                    } else {
                        format!("{first}\n{}", String::from_utf8_lossy(&body))
                    });
                }
                let (status, kind, body) = if page {
                    ("200 OK", "text/html; charset=utf-8", PAGE)
                } else if first.starts_with("POST /save-form ") {
                    ("303 See Other", "text/plain", "")
                } else {
                    ("200 OK", "text/plain", "ok")
                };
                let mut socket = &socket;
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nLocation: /page\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { origin, stop, requests, join: Some(join) }
    }

    fn seen(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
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

fn options(site: &Site) -> BrowserOptions {
    BrowserOptions {
        allowed_origins: vec![site.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    }
}

fn open(site: &Site, holding_forms: bool) -> Chromium {
    let executable = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    let cancel = AtomicBool::new(false);
    let url = format!("{}/page", site.origin);
    if holding_forms {
        Chromium::open_scoped_holding_forms(&executable, &url, &options(site), BrowserLaunch::default(), false, &cancel)
    } else {
        Chromium::open_scoped_with_cancel(&executable, &url, &options(site), &cancel)
    }
    .unwrap()
}

/// A session that has keys (a trusted-input session) and holds form submissions.
fn open_with_keys(site: &Site) -> Chromium {
    let executable = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    let cancel = AtomicBool::new(false);
    let url = format!("{}/page", site.origin);
    let launch = BrowserLaunch { trusted_click: true, ..BrowserLaunch::default() };
    Chromium::open_scoped_holding_forms(&executable, &url, &options(site), launch, false, &cancel).unwrap()
}

fn reference(browser: &mut Chromium, label: &str) -> String {
    browser
        .observe_semantics_with_cancel(&AtomicBool::new(false))
        .unwrap()
        .elements
        .into_iter()
        .find(|element| element.label == label)
        .unwrap_or_else(|| panic!("no {label}"))
        .reference
}

fn text(browser: &mut Chromium) -> String {
    browser.snapshot_with_cancel(&AtomicBool::new(false)).unwrap().text
}

fn wait_for_text(browser: &mut Chromium, expected: &str) {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let seen = text(browser);
        if seen.contains(expected) {
            return;
        }
        assert!(Instant::now() < until, "{expected:?} did not render: {seen}");
        thread::sleep(Duration::from_millis(40));
    }
}

fn has(list: &[Warning], code: &str, kind: &str) -> bool {
    list.iter()
        .any(|warning| warning.code == code && warning.resource_type == Some(kind))
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn fill_check_and_select_writes_are_captured_once_and_timer_writes_are_refused() {
    let site = Site::open();
    let mut browser = open(&site, false);
    let cancel = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);

    let note = reference(&mut browser, "Note");
    let preview = browser
        .fill_observed_for_page_write(&note, "milk", &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the input handler's write was captured");
    assert_eq!(preview.destination.path(), "/autosave");
    assert_eq!(preview.body(), br#"{"note":"milk"}"#);
    assert!(browser.holds_page_write(&preview.binding));
    assert!(site.seen().is_empty());

    // Another interaction that asks for no capture leaves the held write alone; its own write is refused.
    let plain = reference(&mut browser, "Plain");
    let identity = browser.control_identity(&plain).unwrap();
    browser.begin_warning_window();
    browser.click_observed_with_guard(&plain, &cancel, &|| true).unwrap();
    wait_for_text(&mut browser, "refused");
    let window = browser.end_warning_window(false);
    assert!(window.iter().any(Warning::is_write_block), "{window:?}");
    assert!(browser.holds_page_write(&preview.binding));
    assert!(site.seen().is_empty());
    // The same control keeps its identity in a new observation; another control has its own.
    let again = reference(&mut browser, "Plain");
    assert_eq!(browser.control_identity(&again), Some(identity));
    let other = reference(&mut browser, "Save record");
    assert_ne!(browser.control_identity(&other), Some(identity));
    // A second capture is not started over a held write.
    let note = reference(&mut browser, "Note");
    assert_eq!(
        browser
            .fill_observed_for_page_write(&note, "x", &cancel, &|_| true, &|| true)
            .err(),
        Some(DriverError::Unsupported)
    );
    assert!(browser.holds_page_write(&preview.binding));

    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true).unwrap(),
        200
    );
    assert!(!browser.holds_page_write(&preview.binding));
    assert_eq!(site.seen(), ["POST /autosave HTTP/1.1\n{\"note\":\"milk\"}"]);
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true),
        Err(DriverError::Stale)
    );

    let done = reference(&mut browser, "Done");
    let preview = browser
        .check_observed_for_page_write(&done, true, &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the change handler's write was captured");
    assert_eq!(preview.body(), br#"{"done":true}"#);
    browser.cancel_page_write();
    assert!(!browser.holds_page_write(&preview.binding));

    let size = reference(&mut browser, "Size");
    let preview = browser
        .select_observed_for_page_write(&size, "Large", &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the change handler's write was captured");
    assert_eq!(preview.body(), br#"{"size":"l"}"#);
    browser.cancel_page_write();

    // A write a timer sends after the dispatch is not the interaction's own: nothing is held.
    let later = reference(&mut browser, "Later note");
    assert!(
        browser
            .fill_observed_for_page_write(&later, "y", &cancel, &|_| true, &|| true)
            .unwrap()
            .is_none()
    );
    thread::sleep(Duration::from_millis(300));
    let _ = text(&mut browser);
    assert_eq!(site.seen().len(), 1, "{:?}", site.seen());
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_contained_click_keeps_the_document_and_reports_what_it_tried() {
    let site = Site::open();
    let mut browser = open(&site, false);
    let cancel = AtomicBool::new(false);

    let local = reference(&mut browser, "Delete Milk");
    browser.begin_warning_window();
    assert!(
        browser
            .click_observed_contained(&local, &cancel, &|_| true, &|| true, false)
            .unwrap()
            .is_none()
    );
    assert!(browser.end_warning_window(false).is_empty());
    assert!(text(&mut browser).contains("deleted locally"));

    let read = reference(&mut browser, "Delete by read");
    browser.begin_warning_window();
    browser.click_observed_contained(&read, &cancel, &|_| true, &|| true, false).unwrap();
    let window = browser.end_warning_window(false);
    assert!(has(&window, warnings::CONTAINED_REQUEST_BLOCKED, "xhr"), "{window:?}");

    let leave = reference(&mut browser, "Delete and leave");
    browser.begin_warning_window();
    browser.click_observed_contained(&leave, &cancel, &|_| true, &|| true, false).unwrap();
    let window = browser.end_warning_window(false);
    assert!(has(&window, warnings::CONTAINED_REQUEST_BLOCKED, "document"), "{window:?}");
    let page = browser.snapshot_with_cancel(&cancel).unwrap();
    assert!(page.url.ends_with("/page"), "{}", page.url);

    // A navigation that starts after the action returned is stopped the same way and waits for the next report.
    let later = reference(&mut browser, "Delete and leave later");
    browser.begin_warning_window();
    browser.click_observed_contained(&later, &cancel, &|_| true, &|| true, false).unwrap();
    assert!(browser.end_warning_window(false).is_empty());
    let until = Instant::now() + Duration::from_secs(5);
    let mut late = Vec::new();
    while late.is_empty() {
        assert!(Instant::now() < until, "the late navigation was not reported");
        thread::sleep(Duration::from_millis(100));
        let page = browser.snapshot_with_cancel(&cancel).unwrap();
        assert!(page.url.ends_with("/page"), "{}", page.url);
        late = browser.take_warnings(8, 4096);
    }
    assert!(has(&late, warnings::CONTAINED_REQUEST_BLOCKED, "document"), "{late:?}");
    assert!(site.seen().is_empty(), "{:?}", site.seen());

    // With holding, the one write of a contained control is captured instead of refused.
    let save = reference(&mut browser, "Save record");
    let preview = browser
        .click_observed_contained(&save, &cancel, &|_| true, &|| true, true)
        .unwrap()
        .expect("captured");
    assert_eq!(preview.destination.path(), "/save");
    browser.cancel_page_write();
    assert!(site.seen().is_empty());
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_clicked_form_submission_is_held_with_its_exact_bytes_and_sent_once() {
    let site = Site::open();
    let cancel = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);

    // Without holding, a submit button is not a clickable control at all.
    let mut closed = open(&site, false);
    let save = reference(&mut closed, "Save form");
    assert_eq!(
        closed.click_observed_for_page_write(&save, &cancel, &|_| true, &|| true).err(),
        Some(DriverError::Unsupported)
    );
    drop(closed);

    let mut browser = open(&site, true);
    let save = reference(&mut browser, "Save form");
    let identity = browser.control_identity(&save);
    let preview = browser
        .click_observed_for_page_write(&save, &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the submission was held");
    assert_eq!(preview.destination.path(), "/save-form");
    assert_eq!(preview.method(), "POST");
    assert_eq!(preview.body(), b"title=t+%26+u&op=go");
    assert!(site.seen().is_empty());
    let page = browser.snapshot_with_cancel(&cancel).unwrap();
    assert!(page.url.ends_with("/page"), "the document stays: {}", page.url);
    assert!(browser.holds_page_write(&preview.binding));
    let again = reference(&mut browser, "Save form");
    assert_eq!(browser.control_identity(&again), identity);
    // The answer (here a redirect) is reported, never followed or rendered.
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true).unwrap(),
        303
    );
    assert_eq!(site.seen(), ["POST /save-form HTTP/1.1\ntitle=t+%26+u&op=go"]);
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true),
        Err(DriverError::Stale)
    );
    assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));

    // A form the page handles itself submits nothing: the click is an ordinary one.
    let add = reference(&mut browser, "Add item");
    assert!(
        browser
            .click_observed_for_page_write(&add, &cancel, &|_| true, &|| true)
            .unwrap()
            .is_none()
    );
    assert!(text(&mut browser).contains("added in page"));

    // A multipart form has no approvable destination: the button is refused before dispatch.
    let button = reference(&mut browser, "Store file");
    assert_eq!(
        browser.click_observed_for_page_write(&button, &cancel, &|_| true, &|| true).err(),
        Some(DriverError::Stale)
    );

    // A GET form is a navigation: nothing is held, the page's own navigation is aborted, and the
    // caller gets the address the browser built, once.
    let apply = reference(&mut browser, "Apply view");
    assert!(browser.click_observed_for_page_write(&apply, &cancel, &|_| true, &|| true).unwrap().is_none());
    let address = browser.take_form_navigation().expect("the GET submission is handed over");
    assert_eq!((address.path(), address.query()), ("/apply", Some("a=b")));
    assert!(browser.take_form_navigation().is_none());
    assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
    assert_eq!(site.seen().len(), 1, "{:?}", site.seen());

    // A submission a timer makes after the action is aborted, reported, and the document stays.
    let timer = reference(&mut browser, "Queue form");
    assert!(
        browser
            .click_observed_for_page_write(&timer, &cancel, &|_| true, &|| true)
            .unwrap()
            .is_none()
    );
    let until = Instant::now() + Duration::from_secs(5);
    let mut late = Vec::new();
    while late.is_empty() {
        assert!(Instant::now() < until, "the late submission was not reported");
        thread::sleep(Duration::from_millis(100));
        assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
        late = browser.take_warnings(8, 4096);
    }
    assert!(late.iter().any(|w| w.resource_type == Some("document") && w.is_write_block()), "{late:?}");
    assert_eq!(site.seen().len(), 1, "{:?}", site.seen());

    // A held submission ends with the document: a navigation withdraws it.
    let save = reference(&mut browser, "Save form");
    let preview = browser
        .click_observed_for_page_write(&save, &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("held again");
    browser.navigate_with_cancel(&format!("{}/page", site.origin), &cancel).unwrap();
    assert!(!browser.holds_page_write(&preview.binding));
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true),
        Err(DriverError::Stale)
    );
    assert_eq!(site.seen().len(), 1);
}

/// A session that holds no writes (the standard tier): its plain GET forms are navigations, every
/// other form is refused.
#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_session_without_holds_carries_out_a_plain_get_form_only() {
    let site = Site::open();
    let cancel = AtomicBool::new(false);
    let executable = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    let url = format!("{}/page", site.origin);
    let mut browser = Chromium::open_scoped_form_gets(
        &executable, &url, &options(&site), BrowserLaunch::default(), false, &cancel,
    )
    .unwrap();

    // A plain GET form: an ordinary click, and the submission waits for the caller as an address.
    let apply = reference(&mut browser, "Apply view");
    browser.click_observed_with_guard(&apply, &cancel, &|| true).unwrap();
    let address = browser.take_form_navigation().expect("the GET submission is handed over");
    assert_eq!((address.path(), address.query()), ("/apply", Some("a=b")));
    assert!(browser.take_form_navigation().is_none());
    assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
    assert!(site.seen().is_empty(), "{:?}", site.seen());

    // The browser builds the query: the form's own query string is dropped, the field is kept.
    let search = reference(&mut browser, "Run search");
    browser.click_observed_with_guard(&search, &cancel, &|| true).unwrap();
    let address = browser.take_form_navigation().expect("the search is handed over");
    assert_eq!((address.path(), address.query()), ("/search", Some("q=a+b")));

    // A POST form: the click is made, the submission is aborted and reported as a blocked write.
    browser.begin_warning_window();
    let save = reference(&mut browser, "Save form");
    browser.click_observed_with_guard(&save, &cancel, &|| true).unwrap();
    assert!(browser.take_form_navigation().is_none());
    let window = collect_window_of(&mut browser, &cancel);
    assert!(
        window.iter().any(|w| w.resource_type == Some("document") && w.is_write_block()),
        "{window:?}"
    );
    assert!(site.seen().is_empty(), "{:?}", site.seen());
    assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));

    // A form the page handles itself, a multipart form and a button with a form override stay as before.
    let add = reference(&mut browser, "Add item");
    browser.click_observed_with_guard(&add, &cancel, &|| true).unwrap();
    assert!(text(&mut browser).contains("added in page"));
    let store = reference(&mut browser, "Store file");
    assert_eq!(browser.click_observed_with_guard(&store, &cancel, &|| true).err(), Some(DriverError::Stale));
    let over = reference(&mut browser, "Override save");
    assert!(browser.click_observed_with_guard(&over, &cancel, &|| true).is_err());
    assert!(browser.take_form_navigation().is_none());
    assert!(site.seen().is_empty(), "{:?}", site.seen());
}

fn collect_window_of(browser: &mut Chromium, cancel: &AtomicBool) -> Vec<Warning> {
    for _ in 0..8 {
        browser.snapshot_with_cancel(cancel).unwrap();
        thread::sleep(Duration::from_millis(60));
    }
    browser.end_warning_window(false)
}

fn allow_unless_deleting(proof: adl_chromium_driver::ControlAccess<'_>, destination: Option<&url::Url>) -> bool {
    destination.is_none() && !proof.label.contains("Delete")
}

/// Focuses a field the way a person would before typing: a click on a button that moves the focus.
fn focus(browser: &mut Chromium, button: &str) {
    let reference = reference(browser, button);
    browser.click_observed_with_guard(&reference, &AtomicBool::new(false), &|| true).unwrap();
}

fn press_enter(browser: &mut Chromium, field: &str) -> Result<Option<adl_chromium_driver::PageWritePreview>, DriverError> {
    let reference = reference(browser, field);
    browser.press_observed_for_page_write(&reference, PressKey::Enter, &AtomicBool::new(false), &allow_unless_deleting, &|| true)
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn enter_in_a_field_is_held_like_a_click_on_the_default_button_and_refused_when_unprovable() {
    let site = Site::open();
    let mut browser = open_with_keys(&site);
    let cancel = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);

    // Enter submits the form as the default button's click does: the bytes the browser encoded
    // (with the button's own name and value) are held, nothing leaves, the document stays.
    focus(&mut browser, "Focus title");
    let preview = press_enter(&mut browser, "Title").unwrap().expect("the implicit submission was held");
    assert_eq!(preview.destination.path(), "/enter-form");
    assert_eq!(preview.method(), "POST");
    assert_eq!(preview.body(), b"title=t+%26+u&note=n&op=go");
    assert!(site.seen().is_empty());
    assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
    assert!(browser.holds_page_write(&preview.binding));
    // Enter again while it is held does not dispatch a key: nothing changes.
    let keys = text(&mut browser);
    assert!(press_enter(&mut browser, "Title").is_err());
    assert_eq!(text(&mut browser), keys);
    assert!(browser.holds_page_write(&preview.binding));
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true).unwrap(),
        200
    );
    assert_eq!(site.seen(), ["POST /enter-form HTTP/1.1\ntitle=t+%26+u&note=n&op=go"]);
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true),
        Err(DriverError::Stale)
    );

    // A held submission ends with a navigation, and with a cancellation: nothing is sent later.
    focus(&mut browser, "Focus title");
    let preview = press_enter(&mut browser, "Title").unwrap().expect("held again");
    browser.cancel_page_write();
    assert!(!browser.holds_page_write(&preview.binding));
    focus(&mut browser, "Focus title");
    let preview = press_enter(&mut browser, "Title").unwrap().expect("held once more");
    browser.navigate_with_cancel(&format!("{}/page", site.origin), &cancel).unwrap();
    assert!(!browser.holds_page_write(&preview.binding));
    assert_eq!(site.seen().len(), 1, "{:?}", site.seen());

    // A form the page handles itself: the key press is an ordinary one.
    focus(&mut browser, "Focus handled");
    assert!(press_enter(&mut browser, "Handled field").unwrap().is_none());
    assert!(text(&mut browser).contains("entered in page"));
    // Any other key is an ordinary key press.
    focus(&mut browser, "Focus title");
    let home = reference(&mut browser, "Title");
    assert!(
        browser
            .press_observed_for_page_write(&home, PressKey::Home, &cancel, &allow_unless_deleting, &|| true)
            .unwrap()
            .is_none()
    );

    // No usable default button, form overrides, a disabled default button, an action the policy
    // refuses: the key is never sent.
    for (button, field) in [
        ("Focus only", "Only field"),
        ("Focus override", "Override field"),
        ("Focus off", "Off field"),
        ("Focus danger", "Danger field"),
    ] {
        focus(&mut browser, button);
        let before = text(&mut browser);
        assert!(press_enter(&mut browser, field).is_err(), "{field}");
        assert_eq!(text(&mut browser), before, "{field}: no key reached the page");
    }
    assert_eq!(site.seen().len(), 1, "{:?}", site.seen());

    // A GET form is a navigation: nothing is held, the page's own navigation is aborted.
    focus(&mut browser, "Focus query");
    assert!(press_enter(&mut browser, "Query").unwrap().is_none());
    let address = browser.take_form_navigation().expect("the GET submission is handed over");
    assert_eq!((address.path(), address.query()), ("/search", Some("q=a+b")));
    assert!(browser.take_form_navigation().is_none());
    assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
    assert_eq!(site.seen().len(), 1, "{:?}", site.seen());
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM"]
fn a_submission_the_click_handler_makes_itself_is_held_only_when_it_is_provably_the_clicks() {
    let site = Site::open();
    let mut browser = open(&site, true);
    let cancel = AtomicBool::new(false);

    // The click handler of a button of the form calls submit() or requestSubmit(), directly or in a
    // microtask: the held bytes are what the browser encoded for that form.
    for label in ["Script save", "Script request", "Script micro"] {
        let button = reference(&mut browser, label);
        let preview = browser
            .click_observed_for_page_write(&button, &cancel, &|_| true, &|| true)
            .unwrap()
            .unwrap_or_else(|| panic!("{label} was not held"));
        assert_eq!(preview.destination.path(), "/script-form", "{label}");
        assert_eq!(preview.body(), b"s=1&t=l1%0D%0Al2", "{label}");
        assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
        browser.cancel_page_write();
    }
    assert!(site.seen().is_empty());

    // A submission a timer makes right after the click, and a submission of another form with the
    // same address, are not provably the click's: nothing is held, and it is reported.
    for label in ["Script later", "Script twin"] {
        let button = reference(&mut browser, label);
        browser.begin_warning_window();
        let held = browser.click_observed_for_page_write(&button, &cancel, &|_| true, &|| true).unwrap();
        assert!(held.is_none(), "{label}");
        let window = browser.end_warning_window(false);
        assert!(has(&window, warnings::REQUEST_NOT_APPROVABLE, "document"), "{label}: {window:?}");
        assert!(browser.snapshot_with_cancel(&cancel).unwrap().url.ends_with("/page"));
    }
    assert!(site.seen().is_empty(), "{:?}", site.seen());

    // A GET form submitted by the script is a navigation with the address the browser built.
    let button = reference(&mut browser, "Script get");
    assert!(browser.click_observed_for_page_write(&button, &cancel, &|_| true, &|| true).unwrap().is_none());
    let address = browser.take_form_navigation().expect("the GET submission is handed over");
    assert_eq!((address.path(), address.query()), ("/script-get", Some("a=b+c")));
    assert!(site.seen().is_empty());
}
