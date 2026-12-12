use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::*;
use crate::{BrowserOptions, Chromium};

const TITLE: &str = "AgentDeskLink visible isolation fixture";
const PAGE: &str = r#"<!doctype html><title>AgentDeskLink visible isolation fixture</title>
<link rel="icon" href="data:,"><p id="receipt">Static fixture</p>
<script>
  fetch('/data').then(r=>r.text()).then(text=>{document.querySelector('#receipt').textContent=text});
  fetch('/unauthorized-write',{method:'POST',body:'local fixture'}).catch(()=>{});
</script>"#;

struct Fixture {
    origin: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    server: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    fn open() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (observed, done) = (Arc::clone(&requests), Arc::clone(&stop));
        let server = thread::spawn(move || {
            while !done.load(Ordering::Acquire) {
                let Ok((mut connection, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                connection
                    .set_read_timeout(Some(Duration::from_millis(300)))
                    .unwrap();
                let mut reader = BufReader::new(&connection);
                let mut line = String::new();
                if !matches!(reader.read_line(&mut line),Ok(n) if n > 0) {
                    continue;
                }
                let request = line.trim_end().to_owned();
                while !line.trim_end().is_empty() {
                    line.clear();
                    if !matches!(reader.read_line(&mut line),Ok(n) if n > 0) {
                        break;
                    }
                }
                let (mime, body) = if request.starts_with("GET /data ") {
                    ("text/plain", "Scoped script result")
                } else if request.starts_with("GET /other ") {
                    ("text/plain", "Second visible page")
                } else {
                    ("text/html", PAGE)
                };
                observed.lock().unwrap().push(request);
                let _ = write!(
                    connection,
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            origin,
            requests,
            stop,
            server: Some(server),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.server.take().unwrap().join().unwrap();
    }
}

fn x11_window_viewable() -> bool {
    let tree = Command::new("/usr/bin/xwininfo")
        .args(["-root", "-tree"])
        .output()
        .unwrap();
    let decoded = String::from_utf8_lossy(&tree.stdout);
    let Some(window) = decoded
        .lines()
        .filter(|line| line.contains(TITLE))
        .find_map(|line| {
            line.split_whitespace()
                .next()
                .filter(|id| id.starts_with("0x"))
        })
    else {
        return false;
    };
    let window = Command::new("/usr/bin/xwininfo")
        .args(["-id", window])
        .output()
        .unwrap();
    window.status.success()
        && String::from_utf8_lossy(&window.stdout).contains("Map State: IsViewable")
}

fn observe_sink_request(sink: &TcpListener, route: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok((socket, _)) = sink.accept() {
            socket
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut line = String::new();
            let mut reader = BufReader::new(socket);
            if matches!(reader.read_line(&mut line),Ok(n) if n > 0)
                && line.starts_with("GET ")
                && line.contains(route)
            {
                return true;
            }
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
    false
}

#[test]
#[ignore = "use an isolated Xvfb display and ADL_TEST_CHROMIUM"]
fn visible_xvfb_preserves_private_targets_proxy_and_process_cleanup() {
    assert_eq!(std::env::var("ADL_TEST_VISIBLE_XVFB").as_deref(), Ok("1"));
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let url = |path| format!("{}/{path}", fixture.origin);
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        allow_loopback: true,
        javascript: true,
        ..BrowserOptions::default()
    };
    let mode = BrowserLaunchMode::Visible;
    let mut browser = Chromium::open_scoped_with_launch(
        &executable,
        &url("page"),
        &options,
        BrowserLaunch {
            mode,
            ..BrowserLaunch::default()
        },
        &cancel,
    )
    .expect("open visible scoped fixture");
    let profile = browser.profile.as_ref().unwrap().path().to_owned();
    assert!(profile.is_dir());
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let snapshot = browser.snapshot().unwrap();
        if snapshot.text.contains("Scoped script result") && x11_window_viewable() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the scoped document and mapped X11 window must both be observable"
        );
        thread::sleep(Duration::from_millis(30));
    }
    // Extra targets never obtain the Rust broker. Their explicit HTTP requests must
    // reach the closed proxy path, even inside the private browser context.
    let cdp = browser.cdp.as_mut().unwrap();
    let targets = cdp
        .command("Target.getTargets", json!({}), None, deadline, &cancel)
        .unwrap();
    let managed = targets["targetInfos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|target| target["type"] == "page" && target["url"] == url("page"))
        .unwrap();
    let context = managed["browserContextId"].as_str().unwrap();
    let sink = browser.blocked_proxy.as_ref().unwrap().try_clone().unwrap();
    sink.set_nonblocking(true).unwrap();
    for (path, private) in [("outside-default", false), ("outside-private", true)] {
        let route = url(path);
        let mut args = json!({"url":route,"newWindow":true});
        if private {
            args["browserContextId"] = json!(context);
        }
        let until = Instant::now() + Duration::from_secs(8);
        let extra = cdp
            .command("Target.createTarget", args, None, until, &cancel)
            .unwrap();
        let target = string(&extra, "targetId").unwrap();
        assert!(
            observe_sink_request(&sink, &route),
            "unmediated {path} request must reach the sink"
        );
        cdp.command(
            "Target.closeTarget",
            json!({"targetId":target}),
            None,
            until,
            &cancel,
        )
        .unwrap();
    }
    drop(sink);
    assert_eq!(browser.snapshot().unwrap().url, url("page"));
    browser.navigate(&url("other")).unwrap();
    assert!(
        browser
            .snapshot()
            .unwrap()
            .text
            .contains("Second visible page")
    );
    assert!(fixture.requests.lock().unwrap().iter().all(|request|
        !request.contains("outside-") && !request.contains("unauthorized-write")));
    browser.close();
    assert!(
        !profile.exists(),
        "a closed private browser must relinquish the profile"
    );
    assert!(!x11_window_viewable());

    let mut strict = Chromium::open_in_mode_with_cancel(&executable, &url("page"), mode, &cancel)
        .expect("open the original strict profile visibly");
    assert!(strict.snapshot().unwrap().text.contains("Static fixture"));
    assert!(x11_window_viewable());
    strict.close();
    assert!(!x11_window_viewable());
}
