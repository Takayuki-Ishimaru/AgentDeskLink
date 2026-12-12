//! Loopback-only dummy business form server for browser acceptance. Dummy data only.

use crate::{model::SharedApp, scenarios::Stage};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX_BODY: usize = 64 * 1024;
const MAX_HEADER: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; connect-src 'self'; style-src 'none'";

pub fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub fn stage_form(scenario_id: &str, index: usize, stage: &Stage) -> String {
    // Every stage.inputs key renders a control; from_result defaults are ignored (the actor supplies values).
    let inputs: Vec<String> = stage
        .inputs
        .keys()
        .map(|key| {
            format!(
                "      <label>{0} <input name=\"{0}\" aria-label=\"{0}\" type=\"text\" /></label>",
                esc(key)
            )
        })
        .collect();
    let case_json = serde_json::to_string(scenario_id).expect("string serializes");
    format!(
        r#"<!doctype html>
<html lang="ja">
<head><meta charset="utf-8"><title>{id} stage {index}</title></head>
<body>
  <main>
    <h1>{id} / {workflow}</h1>
    <p id="status" role="status">Ready</p>
    <form id="wf" onsubmit="return false">
{inputs}
      <button id="run" type="button" aria-label="Run workflow">Run workflow</button>
    </form>
    <script>
      (() => {{
        const status = document.getElementById('status');
        document.getElementById('run').addEventListener('click', async () => {{
          const form = document.getElementById('wf');
          const inputs = {{}};
          for (const el of form.querySelectorAll('input')) inputs[el.getAttribute('aria-label')] = el.value;
          try {{
            const res = await fetch('/api/execute', {{
              method: 'POST',
              headers: {{ 'content-type': 'application/json' }},
              body: JSON.stringify({{ case_id: {case_json}, stage: {index}, inputs }}),
            }});
            status.textContent = 'RESULT ' + JSON.stringify(await res.json());
          }} catch (err) {{
            status.textContent = 'RESULT ' + JSON.stringify({{ error: 'fetch_failed' }});
          }}
        }});
      }})();
    </script>
  </main>
</body>
</html>
"#,
        id = esc(scenario_id),
        workflow = esc(&stage.workflow),
        inputs = inputs.join("\n"),
    )
}

struct Reply {
    code: u16,
    kind: &'static str,
    body: String,
}

fn reply(code: u16, kind: &'static str, body: impl Into<String>) -> Reply {
    Reply { code, kind, body: body.into() }
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn route(app: &SharedApp, method: &str, target: &str, body: &[u8]) -> Reply {
    let path = target.split(['?', '#']).next().unwrap_or("");
    if method == "GET" {
        let segments: Vec<&str> = path.split('/').collect();
        if let ["", "case", id, index] = segments.as_slice() {
            if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty() {
                if let (Some(case_id), Ok(stage_index)) = (percent_decode(id), index.parse::<usize>()) {
                    let stage = app.lock().ok().and_then(|a| a.definition(&case_id, stage_index as i64));
                    return match stage {
                        Some(stage) => reply(200, "text/html; charset=utf-8", stage_form(&case_id, stage_index, &stage)),
                        None => reply(404, "text/plain; charset=utf-8", "not found"),
                    };
                }
            }
        }
    }
    if path == "/api/execute" {
        if method != "POST" {
            return reply(405, "text/plain; charset=utf-8", "method not allowed");
        }
        let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
            return reply(400, "application/json", r#"{"error":"invalid_json"}"#);
        };
        let stage = parsed["stage"]
            .as_i64()
            .or_else(|| parsed["stage"].as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9e15).map(|f| f as i64));
        match (parsed["case_id"].as_str(), stage, parsed["inputs"].is_object()) {
            (Some(case_id), Some(stage), true) => {
                let result = match app.lock() {
                    Ok(mut app) => app.execute(case_id, stage, &parsed["inputs"]),
                    Err(_) => serde_json::json!({"error": "backend_failed"}),
                };
                reply(200, "application/json", result.to_string())
            }
            _ => reply(400, "application/json", r#"{"error":"invalid_request"}"#),
        }
    } else {
        reply(404, "text/plain; charset=utf-8", "not found")
    }
}

fn read_request(stream: &mut TcpStream) -> io::Result<Option<(String, String, Vec<u8>)>> {
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        if data.len() > MAX_HEADER {
            return Ok(None);
        }
        let remaining = deadline.checked_duration_since(Instant::now()).ok_or(io::ErrorKind::TimedOut)?;
        stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        data.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target)) = (request_line.next(), request_line.next()) else {
        return Ok(None);
    };
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY {
        return Ok(None); // like the original: drop the connection without a reply
    }
    let mut body = data[header_end + 4..].to_vec();
    while body.len() < length {
        let remaining = deadline.checked_duration_since(Instant::now()).ok_or(io::ErrorKind::TimedOut)?;
        stream.set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    Ok(Some((method.to_owned(), target.to_owned(), body)))
}

fn handle(app: &SharedApp, mut stream: TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let Some((method, target, body)) = read_request(&mut stream)? else {
        return Ok(());
    };
    let reply = route(app, &method, &target, &body);
    let reason = match reply.code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let payload = reply.body.as_bytes();
    let head = format!(
        "HTTP/1.1 {} {reason}\r\ncontent-type: {}\r\ncontent-security-policy: {CSP}\r\ncache-control: no-store\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.code,
        reply.kind,
        payload.len()
    );
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    stream.write_all(head.as_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

pub struct WebFixture {
    pub origin: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl WebFixture {
    pub fn start(app: SharedApp) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let origin = format!("http://{}", listener.local_addr()?);
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            while !shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let app = Arc::clone(&app);
                        thread::spawn(move || {
                            let _ = handle(&app, stream);
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        Ok(Self { origin, stop, worker: Some(worker) })
    }

    pub fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for WebFixture {
    fn drop(&mut self) {
        self.close();
    }
}
