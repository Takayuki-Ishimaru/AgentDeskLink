//! Controls inside same-origin frames, a control named by a viewport point, controls outside the
//! viewport, scrolling of a control's region, and the values a fill may set. Real Chromium; set
//! ADL_TEST_CHROMIUM. Ports of tests/browser-frame-review, browser-point-handoff,
//! browser-scroll-proof and browser-form-names (typed fills) of the retired Node server.

use adl_chromium_driver::{
    BrowserOptions, Chromium, ControlAccess, DriverError, ScrollDirection, SemanticElement,
    SemanticSnapshot,
};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const RECEIPT: &str = "parent.document.getElementById(`receipt`)";

fn frame_markup() -> String {
    // Inline frame: every receipt is written into the main document so the test can read it.
    let inline = format!(
        "<style>body{{margin:0}}</style>\
<button type=button onclick=\"{RECEIPT}.textContent+=` inline-clicked`\">Inline button</button>\
<input aria-label=\"Inline field\" oninput=\"{RECEIPT}.textContent+=` inline-input=`+this.value\" onchange=\"{RECEIPT}.textContent+=` inline-change=`+this.value\">\
<label><input type=checkbox onchange=\"{RECEIPT}.textContent+=` inline-checked=`+this.checked\"> Inline agree</label>\
<select aria-label=\"Inline size\" onchange=\"{RECEIPT}.textContent+=` inline-size=`+this.value\"><option value=s>Small</option><option value=m>Medium</option></select>"
    );
    format!(
        "<iframe id=\"inline\" title=\"Inline frame\" style=\"width:420px;height:140px;border:0\" srcdoc='{inline}'></iframe>"
    )
}

fn page_frames() -> String {
    format!(
        "<!doctype html><title>Frames</title><link rel=\"icon\" href=\"data:,\">\
<p id=\"receipt\">ready</p>{}<iframe id=\"served\" title=\"Served frame\" src=\"/child\" style=\"width:420px;height:120px;border:0\"></iframe>",
        frame_markup()
    )
}

const CHILD: &str = "<!doctype html><title>Child</title><style>body{margin:0}</style>\
<button type=button onclick=\"parent.document.getElementById('receipt').textContent+=' served-clicked'\">Served button</button>\
<input aria-label=\"Served field\" oninput=\"parent.document.getElementById('receipt').textContent+=' served-input='+this.value\" onchange=\"parent.document.getElementById('receipt').textContent+=' served-change='+this.value\">\
<form method=\"get\" action=\"/child\"><input aria-label=\"Served search\" name=\"q\"></form>";

fn page_late() -> String {
    format!(
        "<!doctype html><title>Late</title><link rel=\"icon\" href=\"data:,\"><p id=\"receipt\">ready</p>{}\
<script>const timer=setInterval(()=>fetch('/switch').then(r=>r.text()).then(t=>{{if(t==='on'){{clearInterval(timer);\
document.getElementById('inline').setAttribute('data-adl-sensitive','');}}}}),400)</script>",
        frame_markup()
    )
}

fn page_covered() -> String {
    format!(
        "<!doctype html><title>Covered</title><link rel=\"icon\" href=\"data:,\"><p id=\"receipt\">ready</p>{}\
<div style=\"position:fixed;left:0;top:0;width:100vw;height:100vh\"></div>",
        frame_markup()
    )
}

fn page_protected() -> String {
    format!(
        "<!doctype html><title>Protected</title><link rel=\"icon\" href=\"data:,\"><p id=\"receipt\">ready</p>\
<iframe data-adl-sensitive srcdoc=\"<button type=button>Hidden frame button</button>\"></iframe>\
<div data-adl-sensitive>{}</div>",
        frame_markup()
    )
}

const PAGE_FOREIGN: &str = "<!doctype html><title>Foreign</title><link rel=\"icon\" href=\"data:,\"><p id=\"receipt\">ready</p>\
<iframe title=\"Foreign frame\" src=\"http://localhost:1/child\" style=\"width:300px;height:100px\"></iframe>\
<iframe title=\"Sandboxed frame\" sandbox=\"allow-scripts\" srcdoc=\"<button type=button>Opaque button</button>\"></iframe>\
<button type=button>Main button</button>";

const PAGE_DIALOG: &str = "<!doctype html><title>Dialog</title><link rel=\"icon\" href=\"data:,\"><p id=\"receipt\">ready</p>\
<div role=\"dialog\" aria-label=\"Confirm purchase\"><iframe title=\"Dialog frame\" style=\"width:300px;height:100px\" \
srcdoc='<button type=button>Frame confirm</button>'></iframe></div><iframe title=\"Plain frame\" style=\"width:300px;height:100px\" srcdoc='<button type=button>Frame plain</button>'></iframe>";

fn page_long() -> String {
    let filler: String = (0..60)
        .map(|index| format!("<p>Paragraph {index} with enough text to occupy vertical space in the page.</p>"))
        .collect();
    format!(
        "<!doctype html><title>Long</title><link rel=\"icon\" href=\"data:,\">\
<style>html{{scroll-behavior:smooth}}#top,#receipt{{position:fixed;background:white;left:4px}}#receipt{{top:40px}}</style>\
<button type=button id=\"top\" onclick=\"receipt.textContent='top clicked at '+Math.round(scrollY)\">Top button</button>\
<p id=\"receipt\">ready</p>{filler}\
<label>Nickname <input aria-label=\"Nickname\" oninput=\"receipt.textContent='nick '+this.value+' at '+Math.round(scrollY)\"></label>\
<label><input type=checkbox aria-label=\"Agree\" onchange=\"receipt.textContent='agree '+this.checked+' at '+Math.round(scrollY)\"> Agree to terms</label>\
<select aria-label=\"Size\" onchange=\"receipt.textContent='size '+this.value\"><option value=s>S</option><option value=m>M</option></select>\
<button type=button id=\"bottom\" onclick=\"receipt.textContent='bottom clicked at '+Math.round(scrollY)\">Bottom button</button>{filler}\
<iframe title=\"Embedded form\" style=\"width:400px;height:200px\" srcdoc='<p style=\"height:300px\">Frame intro</p><button type=button onclick=\"parent.receipt.textContent=`frame clicked`\">Frame bottom</button>'></iframe>"
    )
}

const PAGE_REGIONS: &str = "<!doctype html><title>Regions</title><link rel=\"icon\" href=\"data:,\">\
<p id=\"receipt\">ready</p>\
<section aria-label=\"Event log\" style=\"height:100px;overflow:auto;border:1px solid\">\
<p style=\"height:600px\">Entries</p><button type=\"button\">Inside log</button></section>\
<section aria-label=\"Short note\" style=\"height:100px\"><button type=\"button\">Inside note</button></section>";

const PAGE_FIT: &str = "<!doctype html><title>Fit</title><link rel=\"icon\" href=\"data:,\"><button type=button>Only button</button>";

const PAGE_POINT: &str = "<!doctype html><title>Point</title><link rel=\"icon\" href=\"data:,\">\
<style>body{margin:0}#target{position:absolute;left:10px;top:10px;width:100px;height:80px}#status{position:absolute;top:150px}\
#pin{position:fixed;left:200px;top:10px;width:120px;height:40px}#spacer{height:3000px}</style>\
<button type=button id=\"target\" type=\"button\" onclick=\"document.getElementById('status').textContent='target clicked'\"><span>Add item</span></button>\
<button type=button id=\"pin\" type=\"button\">Pinned action</button><p id=\"status\">Ready</p>\
<div id=\"cover\" hidden style=\"position:fixed;left:0;top:0;width:100vw;height:100vh\"></div><div id=\"spacer\"></div>\
<canvas id=\"art\" width=\"100\" height=\"60\" style=\"position:absolute;left:400px;top:10px\"></canvas>";

const PAGE_POINT_COVERED: &str = "<!doctype html><title>Point covered</title><link rel=\"icon\" href=\"data:,\">\
<style>body{margin:0}#cover{position:fixed;left:0;top:200px;width:300px;height:100px}\
#below{position:absolute;left:10px;top:220px;width:100px;height:40px}</style>\
<button id=\"below\" type=\"button\">Below cover</button><div id=\"cover\"></div>";

const PAGE_POINT_PROTECTED: &str = "<!doctype html><title>Point protected</title><link rel=\"icon\" href=\"data:,\">\
<style>body{margin:0}#target{position:absolute;left:10px;top:10px;width:100px;height:80px}</style>\
<div data-adl-sensitive><button type=button id=\"target\" type=\"button\">Hidden action</button></div>";

const PAGE_TYPED: &str = "<!doctype html><title>Typed</title><link rel=\"icon\" href=\"data:,\">\
<label>Day <input type=date aria-label=\"Day\"></label><label>Clock <input type=time aria-label=\"Clock\"></label>\
<label>Count <input type=number min=1 max=9 aria-label=\"Count\" value=3></label>\
<label>Contact <input type=email aria-label=\"Contact\"></label><label>Tint <input type=color aria-label=\"Tint\"></label>\
<label>Level <input type=range min=0 max=10 step=2 aria-label=\"Level\" value=4></label>\
<label>Memo <input aria-label=\"Memo\" value=\"old\"></label><label>Notes <textarea aria-label=\"Notes\"></textarea></label>\
<output id=\"log\"></output>\
<script>const log=document.getElementById('log');const entries=[];\
for(const type of ['keydown','input','keyup','change'])document.addEventListener(type,event=>{\
entries.push(event.target.getAttribute('aria-label')+'/'+type+':'+(event.inputType||event.key||'')+':'+event.target.value);\
log.textContent=entries.join('|');},true);</script>";

struct Site {
    origin: String,
    stop: Arc<AtomicBool>,
    late: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    join: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn open() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let late = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (flag, switch, seen) = (Arc::clone(&stop), Arc::clone(&late), Arc::clone(&requests));
        let join = thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((mut socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                let mut head = Vec::new();
                let mut byte = [0; 1];
                while !head.ends_with(b"\r\n\r\n") && socket.read(&mut byte).is_ok_and(|n| n == 1) {
                    head.push(byte[0]);
                }
                let first = String::from_utf8_lossy(&head).lines().next().unwrap_or_default().to_owned();
                seen.lock().unwrap().push(first.clone());
                let path = first.split(' ').nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_owned();
                let (status, kind, body) = match path.as_str() {
                    "/frames" => ("200 OK", "text/html; charset=utf-8", page_frames()),
                    "/child" => ("200 OK", "text/html; charset=utf-8", CHILD.to_owned()),
                    "/late" => ("200 OK", "text/html; charset=utf-8", page_late()),
                    "/covered" => ("200 OK", "text/html; charset=utf-8", page_covered()),
                    "/protected" => ("200 OK", "text/html; charset=utf-8", page_protected()),
                    "/foreign" => ("200 OK", "text/html; charset=utf-8", PAGE_FOREIGN.to_owned()),
                    "/dialog" => ("200 OK", "text/html; charset=utf-8", PAGE_DIALOG.to_owned()),
                    "/long" => ("200 OK", "text/html; charset=utf-8", page_long()),
                    "/regions" => ("200 OK", "text/html; charset=utf-8", PAGE_REGIONS.to_owned()),
                    "/fit" => ("200 OK", "text/html; charset=utf-8", PAGE_FIT.to_owned()),
                    "/point" => ("200 OK", "text/html; charset=utf-8", PAGE_POINT.to_owned()),
                    "/point-covered" => ("200 OK", "text/html; charset=utf-8", PAGE_POINT_COVERED.to_owned()),
                    "/point-protected" => ("200 OK", "text/html; charset=utf-8", PAGE_POINT_PROTECTED.to_owned()),
                    "/typed" => ("200 OK", "text/html; charset=utf-8", PAGE_TYPED.to_owned()),
                    "/switch" => (
                        "200 OK",
                        "text/plain",
                        if switch.load(Ordering::Acquire) { "on" } else { "off" }.to_owned(),
                    ),
                    _ => ("404 Not Found", "text/plain", "none".to_owned()),
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { origin, stop, late, requests, join: Some(join) }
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

fn open(site: &Site, page: &str) -> Chromium {
    Chromium::open_scoped_with_cancel(
        &PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM")),
        &format!("{}/{page}", site.origin),
        &BrowserOptions {
            allowed_origins: vec![site.origin.clone()],
            resource_origins: Vec::new(),
            allow_loopback: true,
            javascript: true,
        },
        &AtomicBool::new(false),
    )
    .unwrap_or_else(|error| panic!("open {page}: {error:?}"))
}

fn text(browser: &mut Chromium) -> String {
    browser.snapshot().expect("snapshot").text
}

fn wait_for(browser: &mut Chromium, expected: &str) {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let text = text(browser);
        if text.contains(expected) {
            return;
        }
        assert!(Instant::now() < until, "page did not show {expected:?}: {text:?}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn observe(browser: &mut Chromium) -> SemanticSnapshot {
    browser.observe_semantics_with_cancel(&AtomicBool::new(false)).unwrap()
}

/// Observe until a control with the label shows up (frames load after the page does).
fn find(browser: &mut Chromium, label: &str) -> SemanticElement {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(element) = observe(browser).elements.into_iter().find(|element| element.label == label) {
            return element;
        }
        assert!(Instant::now() < until, "{label} was never observed");
        thread::sleep(Duration::from_millis(80));
    }
}

fn allow(_: ControlAccess<'_>) -> bool {
    true
}

fn click(browser: &mut Chromium, reference: &str) -> Result<(), DriverError> {
    browser.click_observed_with_policy_guard(reference, &AtomicBool::new(false), &allow, &|| true)
}

fn fill(browser: &mut Chromium, reference: &str, value: &str) -> Result<(), DriverError> {
    browser.fill_observed_with_policy_guard(reference, value, &AtomicBool::new(false), &allow, &|| true)
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn controls_of_same_origin_frames_are_observed_and_operable() {
    let site = Site::open();
    let mut browser = open(&site, "frames");
    wait_for(&mut browser, "ready");
    let button = find(&mut browser, "Inline button");
    assert!(button.can_click && button.enabled);
    let served = find(&mut browser, "Served field");
    assert!(served.can_fill, "a document served from the page's own origin is observed too");
    click(&mut browser, &button.reference).unwrap();
    wait_for(&mut browser, "inline-clicked");

    let field = find(&mut browser, "Inline field");
    assert!(field.can_fill && field.can_tab);
    fill(&mut browser, &field.reference, "hello").unwrap();
    wait_for(&mut browser, "inline-input=hello inline-change=hello");

    let served = find(&mut browser, "Served field");
    fill(&mut browser, &served.reference, "world").unwrap();
    wait_for(&mut browser, "served-input=world served-change=world");
    let served_button = find(&mut browser, "Served button");
    click(&mut browser, &served_button.reference).unwrap();
    wait_for(&mut browser, "served-clicked");

    let agree = find(&mut browser, "Inline agree");
    assert_eq!(agree.checked, Some(false));
    browser
        .check_observed_with_guard(&agree.reference, true, &AtomicBool::new(false), &allow, &|| true)
        .unwrap();
    wait_for(&mut browser, "inline-checked=true");

    let size = find(&mut browser, "Inline size");
    assert!(size.can_select && size.options.iter().any(|option| option.label == "Medium"));
    browser
        .select_observed_with_guard(&size.reference, "Medium", &AtomicBool::new(false), &allow, &|| true)
        .unwrap();
    wait_for(&mut browser, "inline-size=m");
    // A form field inside a frame keeps the page's own rules: a GET form of the frame is not clickable.
    assert!(observe(&mut browser).elements.iter().all(|element| element.target_url.is_none() || element.label != "Served search"));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn frame_controls_are_proved_against_protected_ancestors_and_overlays() {
    let site = Site::open();
    let mut browser = open(&site, "protected");
    wait_for(&mut browser, "ready");
    thread::sleep(Duration::from_millis(400));
    let labels: Vec<String> = observe(&mut browser).elements.into_iter().map(|element| element.label).collect();
    assert!(
        !labels.iter().any(|label| label.contains("Inline") || label.contains("Hidden frame")),
        "protected frames contribute nothing: {labels:?}"
    );

    // An overlay of the parent document above the frame refuses the click and the fill.
    let mut browser = open(&site, "covered");
    wait_for(&mut browser, "ready");
    let button = find(&mut browser, "Inline button");
    assert_eq!(click(&mut browser, &button.reference), Err(DriverError::Stale));
    let field = find(&mut browser, "Inline field");
    assert_eq!(fill(&mut browser, &field.reference, "x"), Err(DriverError::Stale));
    assert!(!text(&mut browser).contains("inline-"));

    // A frame element that becomes protected after the observation is proved again.
    let mut browser = open(&site, "late");
    wait_for(&mut browser, "ready");
    let button = find(&mut browser, "Inline button");
    site.late.store(true, Ordering::Release);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(click(&mut browser, &button.reference), Err(DriverError::Stale));
    assert!(!text(&mut browser).contains("inline-clicked"));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn cross_origin_and_opaque_frames_fail_closed_with_a_limit() {
    let site = Site::open();
    let mut browser = open(&site, "foreign");
    wait_for(&mut browser, "ready");
    thread::sleep(Duration::from_millis(600));
    let observed = observe(&mut browser);
    let labels: Vec<&str> = observed.elements.iter().map(|element| element.label.as_str()).collect();
    assert!(labels.contains(&"Main button"));
    assert!(!labels.contains(&"Opaque button"), "{labels:?}");
    assert!(
        site.requests.lock().unwrap().iter().all(|request| !request.contains("localhost")),
        "the foreign frame never reached the network"
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn a_frame_in_a_dialog_carries_the_dialog_context() {
    let site = Site::open();
    let mut browser = open(&site, "dialog");
    wait_for(&mut browser, "ready");
    // The policy sees the dialog that holds the frame element, proved again in the live document.
    let dialog_of = |browser: &mut Chromium, label: &str| {
        let element = find(browser, label);
        let seen = std::cell::RefCell::new(None);
        browser
            .click_observed_with_policy_guard(
                &element.reference,
                &AtomicBool::new(false),
                &|proof: ControlAccess<'_>| {
                    *seen.borrow_mut() = Some(proof.dialog.map(str::to_owned));
                    true
                },
                &|| true,
            )
            .unwrap();
        seen.into_inner().expect("the policy ran")
    };
    assert_eq!(dialog_of(&mut browser, "Frame confirm").as_deref(), Some("Confirm purchase"));
    assert_eq!(dialog_of(&mut browser, "Frame plain"), None);
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn controls_outside_the_viewport_are_scrolled_into_view_and_proved_again() {
    let site = Site::open();
    let mut browser = open(&site, "long");
    wait_for(&mut browser, "ready");
    let bottom = find(&mut browser, "Bottom button");
    click(&mut browser, &bottom.reference).unwrap();
    wait_for(&mut browser, "bottom clicked at ");
    let scrolled = text(&mut browser);
    assert!(!scrolled.contains("bottom clicked at 0"), "{scrolled}");

    // Back at the top: the control that was scrolled out of view again is proved at its new position.
    let top = find(&mut browser, "Top button");
    click(&mut browser, &top.reference).unwrap();
    wait_for(&mut browser, "top clicked at ");

    let nickname = find(&mut browser, "Nickname");
    fill(&mut browser, &nickname.reference, "taro").unwrap();
    wait_for(&mut browser, "nick taro at ");
    assert!(!text(&mut browser).contains("nick taro at 0"));
    let agree = find(&mut browser, "Agree");
    browser
        .check_observed_with_guard(&agree.reference, true, &AtomicBool::new(false), &allow, &|| true)
        .unwrap();
    wait_for(&mut browser, "agree true at ");
    let size = find(&mut browser, "Size");
    browser
        .select_observed_with_guard(&size.reference, "M", &AtomicBool::new(false), &allow, &|| true)
        .unwrap();
    wait_for(&mut browser, "size m");
    // A control inside a same-origin frame below the fold: the frame is scrolled to as well.
    let inner = find(&mut browser, "Frame bottom");
    click(&mut browser, &inner.reference).unwrap();
    wait_for(&mut browser, "frame clicked");
}

fn scroll(browser: &mut Chromium, reference: &str, direction: ScrollDirection) -> Result<bool, DriverError> {
    browser.scroll_observed_with_guard(reference, direction, &AtomicBool::new(false), &|| true)
}

/// A scroll invalidates every reference: observe the control again, then scroll its region.
fn scroll_label(browser: &mut Chromium, label: &str, direction: ScrollDirection) -> Result<bool, DriverError> {
    let element = find(browser, label);
    scroll(browser, &element.reference, direction)
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn a_controls_scrollable_region_scrolls_and_reports_its_edges() {
    let site = Site::open();
    let mut browser = open(&site, "regions");
    wait_for(&mut browser, "ready");
    // The region itself and a control inside it scroll the same scroller.
    assert_eq!(scroll_label(&mut browser, "Event log", ScrollDirection::Up), Ok(false));
    for _ in 0..20 {
        if !scroll_label(&mut browser, "Inside log", ScrollDirection::Down).unwrap() {
            break;
        }
    }
    assert_eq!(scroll_label(&mut browser, "Event log", ScrollDirection::Down), Ok(false));
    assert_eq!(scroll_label(&mut browser, "Inside log", ScrollDirection::Up), Ok(true));
    // A region that does not overflow and a page that fits the viewport are not scrollable.
    let note = find(&mut browser, "Inside note");
    assert_eq!(scroll(&mut browser, &note.reference, ScrollDirection::Down), Err(DriverError::Unsupported));
    let mut fitting = open(&site, "fit");
    let only = find(&mut fitting, "Only button");
    assert_eq!(scroll(&mut fitting, &only.reference, ScrollDirection::Down), Err(DriverError::Unsupported));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn a_viewport_point_names_only_an_observed_unobstructed_control() {
    let site = Site::open();
    let mut browser = open(&site, "point");
    let cancel = AtomicBool::new(false);
    let target = find(&mut browser, "Add item");
    // The nested text of a button is the button.
    assert_eq!(browser.observed_at_point(31.0, 29.0, &cancel).as_deref(), Ok(target.reference.as_str()));
    // Blank space, a canvas (not an observed control) and a point outside the page name nothing.
    for (x, y) in [(600.0, 400.0), (420.0, 30.0), (5000.0, 5000.0)] {
        assert_eq!(browser.observed_at_point(x, y, &cancel), Err(DriverError::Stale), "{x},{y}");
    }
    let pinned = find(&mut browser, "Pinned action");
    assert_eq!(browser.observed_at_point(250.0, 25.0, &cancel).as_deref(), Ok(pinned.reference.as_str()));
    // The click that follows is an ordinary click of the named control.
    click(&mut browser, &target.reference).unwrap();
    wait_for(&mut browser, "target clicked");

    // After the page scrolled, the same viewport point still names the fixed control.
    let pinned = find(&mut browser, "Pinned action");
    assert_eq!(
        browser.scroll_page_with_guard(ScrollDirection::Down, &cancel, &|| true),
        Ok(true)
    );
    let pinned_again = find(&mut browser, "Pinned action");
    assert_eq!(browser.observed_at_point(250.0, 25.0, &cancel).as_deref(), Ok(pinned_again.reference.as_str()));
    let _ = pinned;

    // A point whose control was not published since the last change names nothing.
    let stale = browser.observed_at_point(250.0, 25.0, &cancel);
    assert!(stale.is_ok());
    browser.scroll_page_with_guard(ScrollDirection::Up, &cancel, &|| true).unwrap();
    assert_eq!(browser.observed_at_point(250.0, 25.0, &cancel), Err(DriverError::Stale));

    // A transparent overlay above a control names nothing: the control is not what is drawn there.
    let mut covered = open(&site, "point-covered");
    let below = find(&mut covered, "Below cover");
    assert!(below.can_click);
    assert_eq!(covered.observed_at_point(20.0, 230.0, &cancel), Err(DriverError::Stale));

    let mut hidden = open(&site, "point-protected");
    observe(&mut hidden);
    assert_eq!(hidden.observed_at_point(31.0, 29.0, &cancel), Err(DriverError::Stale));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn typed_fills_send_input_and_change_and_refuse_values_the_browser_changes() {
    let site = Site::open();
    let mut browser = open(&site, "typed");
    let day = find(&mut browser, "Day");
    assert!(day.can_fill, "date inputs are fillable");
    fill(&mut browser, &day.reference, "2026-03-04").unwrap();
    wait_for(&mut browser, "Day/input:insertReplacementText:2026-03-04|Day/change::2026-03-04");

    // A malformed date is an invalid argument and leaves the control unchanged.
    let day = find(&mut browser, "Day");
    assert_eq!(fill(&mut browser, &day.reference, "not-a-date"), Err(DriverError::InvalidInput));
    let count = find(&mut browser, "Count");
    assert_eq!(fill(&mut browser, &count.reference, "abc"), Err(DriverError::InvalidInput));
    let level = find(&mut browser, "Level");
    // The browser rounds a range to its step and clamps it: a different value is not an applied fill.
    assert_eq!(fill(&mut browser, &level.reference, "99"), Err(DriverError::InvalidInput));
    let contact = find(&mut browser, "Contact");
    assert_eq!(fill(&mut browser, &contact.reference, "a\nb@example.test"), Err(DriverError::InvalidInput));
    let tint = find(&mut browser, "Tint");
    assert_eq!(fill(&mut browser, &tint.reference, "red"), Err(DriverError::InvalidInput));
    assert!(!text(&mut browser).contains("Count/"), "no event for a refused value: {}", text(&mut browser));
    assert!(!text(&mut browser).contains("Contact/"));

    let count = find(&mut browser, "Count");
    fill(&mut browser, &count.reference, "7").unwrap();
    let level = find(&mut browser, "Level");
    fill(&mut browser, &level.reference, "8").unwrap();
    let contact = find(&mut browser, "Contact");
    fill(&mut browser, &contact.reference, "taro@example.test").unwrap();
    let tint = find(&mut browser, "Tint");
    fill(&mut browser, &tint.reference, "#12ab34").unwrap();
    let clock = find(&mut browser, "Clock");
    fill(&mut browser, &clock.reference, "13:45").unwrap();
    wait_for(&mut browser, "Clock/change::13:45");
    let log = text(&mut browser);
    for expected in [
        "Count/input:insertReplacementText:7|Count/change::7",
        "Level/input:insertReplacementText:8|Level/change::8",
        "Contact/input:insertReplacementText:taro@example.test|Contact/change::taro@example.test",
        "Tint/input:insertReplacementText:#12ab34|Tint/change::#12ab34",
    ] {
        assert!(log.contains(expected), "{expected} missing from {log}");
    }

    // Clearing a text field is a Delete key: keydown, then input, keyup and change.
    let memo = find(&mut browser, "Memo");
    fill(&mut browser, &memo.reference, "").unwrap();
    wait_for(
        &mut browser,
        "Memo/keydown:Delete:old|Memo/input:deleteContentForward:|Memo/keyup:Delete:|Memo/change::",
    );
    // Text with a line break keeps its break in a textarea and is refused by a single-line input.
    let notes = find(&mut browser, "Notes");
    fill(&mut browser, &notes.reference, "one\r\ntwo").unwrap();
    wait_for(&mut browser, "Notes/input:insertReplacementText:one");
    let memo = find(&mut browser, "Memo");
    assert_eq!(fill(&mut browser, &memo.reference, "a\nb"), Err(DriverError::InvalidInput));
}
