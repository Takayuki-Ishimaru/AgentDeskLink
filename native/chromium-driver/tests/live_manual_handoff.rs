use adl_chromium_driver::{
    BrowserLaunch, BrowserLaunchMode, BrowserOptions, Chromium, HandoffControl,
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type Request = (String, String, Vec<u8>);

struct Site {
    origin: String,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Site {
    fn start(handler: impl Fn(&str) -> String + Send + 'static) -> Self {
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let output = Arc::clone(&requests);
        let cancelled = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            while !cancelled.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = socket.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut request = String::new();
                if reader
                    .read_line(&mut request)
                    .ok()
                    .is_none_or(|bytes| bytes == 0)
                {
                    continue;
                }
                let mut headers = String::new();
                loop {
                    let previous = headers.len();
                    if reader
                        .read_line(&mut headers)
                        .ok()
                        .is_none_or(|bytes| bytes == 0)
                        || &headers[previous..] == "\r\n"
                    {
                        break;
                    }
                }
                let len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let mut body = vec![0; len.min(65536)];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                output
                    .lock()
                    .unwrap()
                    .push((request.clone(), headers.to_ascii_lowercase(), body));
                let _ = stream.write_all(handler(&request).as_bytes());
            }
        });
        Self {
            origin,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.worker.take().unwrap().join().unwrap();
    }
}

fn response(headers: &str, status: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Test\r\nContent-Type: text/html\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
#[ignore = "requires native Chromium and a dedicated X display"]
fn manual_visible_handoff_delivers_only_same_origin_and_preserves_login_cookie() {
    let chrome = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("Chromium executable"));
    let foreign = Site::start(|_| response("", 200, "foreign"));
    let foreign_origin = foreign.origin.clone();
    let phase = Arc::new(AtomicUsize::new(0));
    let commands = Arc::clone(&phase);
    let site = Site::start(move |request| {
        if request.starts_with("GET /poll ") {
            return response("", 200, &commands.load(Ordering::Acquire).to_string());
        }
        if request.starts_with("POST /submit ") {
            return response(
                "Set-Cookie: signed=approved; Path=/; HttpOnly; SameSite=Lax\r\nLocation: /result\r\n",
                303,
                "",
            );
        }
        if request.starts_with("POST /jump ") {
            return response(&format!("Location: {foreign_origin}/escaped\r\n"), 307, "");
        }
        if request.starts_with("GET /result ") {
            return response(
                "",
                200,
                "<h1>Logged in</h1><script>setTimeout(() => fetch('/after', {method:'POST'}), 1200);</script>",
            );
        }
        response(
            "Set-Cookie: initial=seed; Path=/; HttpOnly; SameSite=Lax\r\n",
            200,
            r#"<!doctype html><h1>Login</h1>
<form action="/submit" method="post"><input name="secret" value="demo"></form>
<script>
let sent = false;
fetch('/before', {method:'POST'}).catch(() => {});
setInterval(async () => {
    if (sent) return;
    try {
        if ((await(await fetch('/poll')).text()) === '1' && !sent) {
            sent = true;
            try { await fetch('/jump', {method:'POST'}); } catch (_) {}
            document.forms[0].requestSubmit();
        }
    } catch (_) {}
}, 120);
</script>"#,
        )
    });
    let no_cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_for_handoff(
        &chrome,
        &site.origin,
        &BrowserOptions {
            allowed_origins: vec![site.origin.clone(), foreign.origin.clone()],
            allow_loopback: true,
            javascript: true,
            ..BrowserOptions::default()
        },
        BrowserLaunch {
            mode: BrowserLaunchMode::Visible,
            ..BrowserLaunch::default()
        },
        &no_cancel,
    )
    .unwrap();
    let binding = browser.handoff_binding(&no_cancel).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    let control = || HandoffControl::new(until, Arc::new(AtomicBool::new(false)), || true).unwrap();
    assert!(
        browser
            .begin_handoff(&[0; 32], control(), &no_cancel)
            .is_err()
    );
    browser
        .begin_handoff(&binding, control(), &no_cancel)
        .unwrap();
    phase.store(1, Ordering::Release);
    while !site
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|(line, _, _)| line.starts_with("GET /result "))
    {
        assert!(Instant::now() < until, "manual form and redirect did not reach the fixture; requests: {:?}",
            site.requests.lock().unwrap().iter().map(|(line, _, _)| line).collect::<Vec<_>>());
        browser.pump_handoff().unwrap();
    }
    let loaded = Instant::now() + Duration::from_millis(200);
    while Instant::now() < loaded {
        browser.pump_handoff().unwrap();
    }
    browser.end_handoff(&no_cancel).unwrap();
    assert!(
        browser
            .snapshot_with_cancel(&no_cancel)
            .unwrap()
            .text
            .contains("Logged in")
    );
    browser
        .navigate_with_cancel(&format!("{}/result", site.origin), &no_cancel)
        .unwrap();
    thread::sleep(Duration::from_millis(1400));
    browser.snapshot_with_cancel(&no_cancel).unwrap();
    let requests = site.requests.lock().unwrap();
    assert!(
        !requests
            .iter()
            .any(|(line, _, _)| line.starts_with("POST /before "))
    );
    assert!(
        !requests
            .iter()
            .any(|(line, _, _)| line.starts_with("POST /after "))
    );
    let (_, headers, body) = requests
        .iter()
        .find(|(line, _, _)| line.starts_with("POST /submit "))
        .unwrap();
    assert_eq!(body, b"secret=demo");
    assert!(
        headers.contains("cookie: initial=seed"),
        "manual form did not include browser cookie: {headers}"
    );
    let reads: Vec<_> = requests
        .iter()
        .filter(|(line, _, _)| line.starts_with("GET /result "))
        .collect();
    assert_eq!(reads.len(), 2);
    assert!(
        reads
            .iter()
            .all(|(_, headers, _)| headers.contains("signed=approved")),
        "resume lost Chromium-managed cookies"
    );
    assert!(
        foreign.requests.lock().unwrap().is_empty(),
        "cross-origin redirect dispatched"
    );
}
