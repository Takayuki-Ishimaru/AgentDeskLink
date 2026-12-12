//! `adl_gesture` over stdio against real Chromium, through the legacy `gestures` configuration.
//!
//! Ports tests/visual-features-engine.test.ts, visual-features-mcp.test.ts and the engine-facing
//! parts of visual-lifecycle.test.ts for browser targets.

use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::{Duration, Instant},
};

const CANVAS: &str = "<!doctype html><meta charset=\"utf-8\"><title>Gesture canvas</title><style>body{margin:0;background:#eee}#board{position:absolute;left:10px;top:10px;width:600px;height:250px;touch-action:none}#status{position:absolute;left:10px;top:390px}</style>\n<canvas id=\"board\" width=\"600\" height=\"250\"></canvas><div role=\"status\" id=\"status\">Ready</div><script>\nconst board=document.getElementById('board'),ctx=board.getContext('2d'),status=document.getElementById('status');let x=20,y=20,mouse=false,touch=false,trusted=true,pointerType='',startX=0;\nfunction paint(){ctx.fillStyle='white';ctx.fillRect(0,0,600,250);ctx.fillStyle='#f00';ctx.fillRect(x,y,40,40);ctx.fillStyle='#00f';ctx.fillRect(450,150,100,80)}paint();\nboard.addEventListener('pointerdown',e=>{if(e.pointerType!=='mouse')return;mouse=true;trusted&&=e.isTrusted;pointerType=e.pointerType;});\nboard.addEventListener('pointermove',e=>{if(!mouse||e.pointerType!=='mouse')return;trusted&&=e.isTrusted;x=e.clientX-30;y=e.clientY-30;paint();});\nboard.addEventListener('pointerup',e=>{if(!mouse||e.pointerType!=='mouse')return;mouse=false;trusted&&=e.isTrusted;status.textContent=`Drag ended x=${Math.round(x)} y=${Math.round(y)} trusted=${trusted} pointer=${pointerType}`;});\nboard.addEventListener('touchstart',e=>{touch=true;trusted&&=e.isTrusted;startX=e.touches[0].clientX;e.preventDefault();},{passive:false});\nboard.addEventListener('touchmove',e=>{if(!touch)return;trusted&&=e.isTrusted;x=20+e.touches[0].clientX-startX;paint();e.preventDefault();},{passive:false});\nboard.addEventListener('touchend',e=>{if(!touch)return;touch=false;trusted&&=e.isTrusted;status.textContent=`Swipe ended x=${Math.round(x)} trusted=${trusted} touch=${e instanceof TouchEvent}`;e.preventDefault();},{passive:false});\n</script>";

/// A 400x200 board whose content decides what a gesture may touch; raw mouse events are counted.
fn board(content: &str, script: &str) -> String {
    format!(
        "<!doctype html><title>Gesture board</title><style>body{{margin:0}}#board{{position:absolute;left:10px;top:10px;width:400px;height:200px;touch-action:none}}#danger,#art{{position:absolute;left:10px;top:10px;width:100px;height:60px;background:red}}#counts{{position:absolute;left:10px;top:260px}}</style><div id=\"board\">{content}</div><p id=\"counts\">counts 0/0/0</p><script>window.clicks=0;window.presses=0;window.releases=0;const show=()=>document.getElementById('counts').textContent='counts '+window.presses+'/'+window.releases+'/'+window.clicks;window.addEventListener('mousedown',()=>{{window.presses++;show()}});window.addEventListener('mouseup',()=>{{window.releases++;show()}});window.addEventListener('click',()=>{{window.clicks++;show()}});{script}</script>"
    )
}

struct Site {
    origin: String,
    stopped: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Site {
    fn start(pages: Vec<(&'static str, String)>) -> Self {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", socket.local_addr().unwrap());
        socket.set_nonblocking(true).unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let pages = Arc::new(Mutex::new(pages));
        let worker = thread::spawn(move || {
            while !stop.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = socket.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut first = String::new();
                if !matches!(reader.read_line(&mut first), Ok(n) if n != 0) {
                    continue;
                }
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(n) if n > 2 => {
                            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                length = value.trim().parse::<usize>().unwrap_or(0);
                            }
                        }
                        _ => break,
                    }
                }
                let mut body = vec![0; length.min(4096)];
                let _ = reader.read_exact(&mut body);
                let path = first.split_whitespace().nth(1).unwrap_or("/");
                let page = pages
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(name, _)| *name == path)
                    .map(|(_, page)| page.clone());
                let (status, page) = match page {
                    Some(page) => ("200 OK", page),
                    None => ("404 Not Found", String::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                    page.len()
                );
            }
        });
        Self {
            origin,
            stopped,
            worker: Some(worker),
        }
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    next: u64,
}

impl Client {
    fn launch(config: &Path, directory: &Path, browser: &OsStr) -> Self {
        let executable = std::env::var_os("ADL_NATIVE_TEST_SERVER")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_agentdesklink").into());
        let mut command = Command::new(executable);
        command
            .current_dir(directory)
            .arg("--config")
            .arg(config)
            .env("PATH", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for key in [
            "ADL_MCP_PERMISSIONS",
            "ADL_MCP_RUNTIME_SETTINGS",
            "ADL_OPERATION_CONTROL",
            "ADL_OPERATION_EPOCH",
            "ADL_APPROVAL_URL",
            "ADL_APPROVAL_TOKEN",
            "ADL_APPROVAL_EPOCH",
            "ADL_NATIVE_BROWSER_JAVASCRIPT",
        ] {
            command.env_remove(key);
        }
        command.env("ADL_BROWSER_EXECUTABLE", browser);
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
        let mut client = Self {
            child,
            input,
            output,
            next: 0,
        };
        let init = client.rpc(
            "initialize",
            json!({"protocolVersion":"2025-11-25","clientInfo":{"name":"gesture-test","version":"1"},"capabilities":{}}),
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
            .recv_timeout(Duration::from_secs(60))
            .expect("native MCP reply");
        assert_eq!(response["id"], id);
        response
    }

    /// The structured result and every content block, as an MCP client receives them.
    fn tool(&mut self, name: &str, args: Value) -> (Value, Vec<Value>) {
        let wire = self.rpc("tools/call", json!({"name":name,"arguments":args}));
        let blocks = wire["result"]["content"].as_array().unwrap().clone();
        let metadata =
            serde_json::from_str(blocks[0]["text"].as_str().unwrap_or_else(|| panic!("{name}: {wire}")))
                .unwrap();
        (metadata, blocks)
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        self.tool(name, args).0
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.input.take();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Fixture {
    client: Client,
    _site: Site,
    _directory: tempfile::TempDir,
}

fn chromium() -> std::ffi::OsString {
    std::env::var_os("ADL_NATIVE_TEST_CHROMIUM").expect("ADL_NATIVE_TEST_CHROMIUM")
}

/// One legacy target per page, each with visual capture and the standard two gesture surfaces.
fn fixture(pages: Vec<(&'static str, String)>, extra: Value, gestures: bool) -> Fixture {
    let names: Vec<_> = pages.iter().map(|(name, _)| *name).collect();
    let site = Site::start(pages);
    let directory = tempfile::tempdir().unwrap();
    let targets: Vec<_> = names
        .iter()
        .map(|name| {
            let alias = name.trim_start_matches('/');
            let mut target = json!({
                "id":alias, "label":alias, "classification":"PUBLIC",
                "url":format!("{}{name}", site.origin), "visual":{"enabled":true}});
            if gestures {
                target["gestures"] = json!({"enabled":true,"surfaces":[
                    {"id":"board","selector":"#board","kinds":["drag","swipe"]},
                    {"id":"drag-only","selector":"#board","kinds":["drag"]}]});
            }
            target
        })
        .collect();
    let mut settings = json!({"allowLoopback":true,"allowedOrigins":[site.origin],"browserTargets":targets});
    for (key, value) in extra.as_object().unwrap() {
        settings[key] = value.clone();
    }
    let path = directory.path().join("legacy.json");
    std::fs::write(&path, settings.to_string()).unwrap();
    let client = Client::launch(&path, directory.path(), &chromium());
    Fixture {
        client,
        _site: site,
        _directory: directory,
    }
}

struct Opened {
    session: Value,
    frame: Value,
    revision: Value,
}

impl Fixture {
    fn open(&mut self, alias: &str) -> Value {
        let opened = self.client.call("adl_open", json!({"target_id":alias}));
        assert_eq!(opened["ok"], true, "{opened}");
        opened
    }

    fn capture(&mut self, session: &Value) -> Opened {
        let (frame, blocks) = self
            .client
            .tool("adl_capture", json!({"session_id":session,"max_dimension":128}));
        assert_eq!(frame["ok"], true, "{frame}");
        assert_eq!(blocks[1]["mimeType"], "image/png");
        Opened {
            session: session.clone(),
            frame: frame["frame_id"].clone(),
            revision: frame["revision"].clone(),
        }
    }

    fn gesture(&mut self, frame: &Opened, surface: &str, kind: &str, points: Value) -> (Value, Vec<Value>) {
        self.client.tool(
            "adl_gesture",
            json!({"session_id":frame.session,"frame_id":frame.frame,"expected_revision":frame.revision,
                "surface_id":surface,"kind":kind,"points":points}),
        )
    }

    fn page_text(&mut self, session: &Value) -> String {
        self.client
            .call("adl_observe", json!({"session_id":session,"view":"document"}))
            .to_string()
    }
}

fn drag_path() -> Value {
    json!([{"x":50,"y":50,"t_ms":0},{"x":150,"y":80,"t_ms":50},{"x":260,"y":120,"t_ms":100}])
}

fn swipe_path() -> Value {
    json!([{"x":50,"y":50,"t_ms":0},{"x":120,"y":50,"t_ms":50},{"x":200,"y":50,"t_ms":100}])
}

fn short_path() -> Value {
    json!([{"x":50,"y":50,"t_ms":0},{"x":53,"y":50,"t_ms":30}])
}

/// A tool nobody configured is not even callable: the server refuses it before any session is touched.
fn assert_unlisted(client: &mut Client, session: &Value, frame: &Opened) {
    let wire = client.rpc(
        "tools/call",
        json!({"name":"adl_gesture","arguments":{"session_id":session,"frame_id":frame.frame,
            "expected_revision":frame.revision,"surface_id":"board","kind":"drag","points":drag_path()}}),
    );
    let refused = wire.get("error").is_some()
        || wire["result"]["isError"] == true;
    assert!(refused, "{wire}");
}

fn error_code(result: &Value) -> &str {
    result["error"]["code"].as_str().unwrap_or("")
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn gestures_drag_and_swipe_return_the_release_receipt_and_a_fresh_image() {
    let mut f = fixture(vec![("/canvas", CANVAS.into())], json!({}), true);
    // Discovery: only ids and kinds are reported, never selectors.
    let targets = f.client.call("adl_targets", json!({"surface":"browser"}));
    let row = &targets["targets"][0];
    assert_eq!(row["gesture_surfaces"][0], json!({"id":"board","kinds":["drag","swipe"]}));
    assert!(!targets.to_string().contains("#board"));
    let tools = f.client.rpc("tools/list", json!({}));
    assert!(tools["result"]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "adl_gesture"));
    let opened = f.open("canvas");
    assert!(opened["capabilities"].as_array().unwrap().contains(&json!("gesture")), "{opened}");
    let session = opened["session_id"].clone();

    let before = f.capture(&session);
    let (after, blocks) = f.gesture(&before, "board", "drag", drag_path());
    assert_eq!(after["ok"], true, "{after}");
    assert_eq!(after["gesture"]["released_input"], true);
    assert_eq!(after["gesture"]["kind"], "drag");
    assert_eq!(after["gesture"]["points_executed"], 3);
    assert_eq!(after["gesture"]["verified"], "input_sequence_completed");
    assert_eq!(after["gesture"]["input_backend"], "mouse_drag");
    assert_ne!(after["frame_id"], before.frame);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[1]["mimeType"], "image/png");
    // The base64 lives only in the image block.
    assert!(!blocks[0]["text"].as_str().unwrap().contains(blocks[1]["data"].as_str().unwrap()));
    assert!(f.page_text(&session).contains("Drag ended x=230 y=90 trusted=true pointer=mouse"));

    // The old frame, its revision and its coordinates are spent.
    let spent = f.gesture(&before, "board", "drag", drag_path()).0;
    assert!(["E_STALE_STATE", "E_TARGET_NOT_FOUND"].contains(&error_code(&spent)), "{spent}");

    let next = f.capture(&session);
    let (swiped, _) = f.gesture(&next, "board", "swipe", swipe_path());
    assert_eq!(swiped["ok"], true, "{swiped}");
    assert_eq!(swiped["gesture"]["input_backend"], "touch_swipe");
    assert!(f.page_text(&session).contains("Swipe ended x=170 trusted=true touch=true"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn historical_frames_wrong_revisions_foreign_sessions_and_bad_arguments_never_reach_the_page() {
    let mut f = fixture(vec![("/canvas", CANVAS.into())], json!({}), true);
    let session = f.open("canvas")["session_id"].clone();
    let first = f.capture(&session);
    let latest = f.capture(&session);
    // A historical frame.
    assert_eq!(error_code(&f.gesture(&first, "board", "drag", drag_path()).0), "E_STALE_STATE");
    // A wrong revision on the latest frame.
    let wrong = Opened {
        session: session.clone(),
        frame: latest.frame.clone(),
        revision: json!(latest.revision.as_u64().unwrap() + 1),
    };
    assert_eq!(error_code(&f.gesture(&wrong, "board", "drag", drag_path()).0), "E_STALE_STATE");
    // Another session's coordinates.
    let other = f.open("canvas")["session_id"].clone();
    let foreign = Opened {
        session: other.clone(),
        frame: latest.frame.clone(),
        revision: latest.revision.clone(),
    };
    assert_eq!(error_code(&f.gesture(&foreign, "board", "drag", drag_path()).0), "E_TARGET_NOT_FOUND");
    // Unknown surface, a kind the surface does not allow, a backend a browser cannot use.
    let unknown = f.gesture(&latest, "missing", "drag", drag_path()).0;
    assert_eq!(error_code(&unknown), "E_POLICY_DENIED");
    assert!(unknown["error"]["safe_message"].as_str().unwrap().contains("gesture_surface_not_found"));
    let kind = f.gesture(&latest, "drag-only", "swipe", swipe_path()).0;
    assert_eq!(error_code(&kind), "E_POLICY_DENIED");
    assert!(kind["error"]["safe_message"].as_str().unwrap().contains("gesture_kind_not_allowed"));
    for (kind, backend) in [("swipe", "scroll"), ("drag", "touch")] {
        let (result, _) = f.client.tool(
            "adl_gesture",
            json!({"session_id":session,"frame_id":latest.frame,"expected_revision":latest.revision,
                "surface_id":"board","kind":kind,"swipe_backend":backend,
                "points":if kind == "drag" { drag_path() } else { swipe_path() }}),
        );
        assert_eq!(error_code(&result), "E_UNSUPPORTED_ACTION", "{result}");
    }
    // Malformed paths: one point, repeated time, no movement, outside the viewport, extra keys.
    for points in [
        json!([{"x":50,"y":50,"t_ms":0}]),
        json!([{"x":50,"y":50,"t_ms":0},{"x":60,"y":50,"t_ms":0}]),
        json!([{"x":50,"y":50,"t_ms":0},{"x":50,"y":50,"t_ms":30}]),
        json!([{"x":50,"y":50,"t_ms":1},{"x":60,"y":50,"t_ms":30}]),
        json!([{"x":50,"y":50,"t_ms":0},{"x":9999,"y":50,"t_ms":30}]),
        json!([{"x":50,"y":50,"t_ms":0},{"x":60,"y":50,"t_ms":6000}]),
        json!([{"x":50,"y":50,"t_ms":0},{"x":60,"y":50,"t_ms":30,"extra":1}]),
    ] {
        let result = f.gesture(&latest, "board", "drag", points.clone()).0;
        assert_eq!(error_code(&result), "E_INVALID_ARGUMENT", "{points}: {result}");
    }
    // Nothing above reached the page, and the capture was never spent.
    assert!(f.page_text(&session).contains("Ready"));
    assert_eq!(f.gesture(&latest, "board", "drag", drag_path()).0["ok"], true);
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn a_target_without_gestures_and_the_read_only_tier_deny_them() {
    let mut f = fixture(vec![("/canvas", CANVAS.into())], json!({}), false);
    let tools = f.client.rpc("tools/list", json!({}));
    assert!(!tools["result"]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "adl_gesture"));
    let opened = f.open("canvas");
    assert!(!opened["capabilities"].as_array().unwrap().contains(&json!("gesture")));
    let session = opened["session_id"].clone();
    let frame = f.capture(&session);
    assert_unlisted(&mut f.client, &session, &frame);
    assert!(f.page_text(&session).contains("Ready"));
    drop(f);

    let mut read_only = fixture(
        vec![("/canvas", CANVAS.into())],
        json!({"operationMode":"read_only"}),
        true,
    );
    let opened = read_only.open("canvas");
    assert!(!opened["capabilities"].as_array().unwrap().contains(&json!("gesture")));
    let session = opened["session_id"].clone();
    let frame = read_only.capture(&session);
    assert_unlisted(&mut read_only.client, &session, &frame);
    assert!(read_only.page_text(&session).contains("Ready"));
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn consequential_content_and_a_moving_surface_stop_the_gesture() {
    let danger = board(
        "<div id=\"danger\" role=\"button\" aria-label=\"Delete account\" onclick=\"window.clicks++\">Delete account</div>",
        "",
    );
    let moving = board(
        "<canvas id=\"art\"></canvas>",
        "document.getElementById('board').addEventListener('mousedown',()=>{document.getElementById('board').style.left='20px'},{once:true});",
    );
    let mut f = fixture(vec![("/danger", danger), ("/moving", moving)], json!({}), true);

    let session = f.open("danger")["session_id"].clone();
    let frame = f.capture(&session);
    let refused = f.gesture(&frame, "board", "drag", short_path()).0;
    assert_eq!(error_code(&refused), "E_POLICY_DENIED", "{refused}");
    assert!(f.page_text(&session).contains("counts 0/0/0"));
    // A refusal before input leaves the session and its frame intact.
    f.capture(&session);

    let session = f.open("moving")["session_id"].clone();
    let frame = f.capture(&session);
    let stopped = f.gesture(&frame, "board", "drag", short_path()).0;
    assert_eq!(error_code(&stopped), "E_ACTION_UNCERTAIN", "{stopped}");
    assert_eq!(stopped["error"]["may_have_executed"], true);
    // The press went out and was released exactly once, with no click.
    assert!(f.page_text(&session).contains("counts 1/1/0"));
    // Coordinates from before the input are gone.
    let (old, _) = f.client.tool("adl_capture", json!({"session_id":session,"frame_id":frame.frame}));
    assert_eq!(error_code(&old), "E_TARGET_NOT_FOUND", "{old}");
}

#[test]
#[ignore = "set ADL_NATIVE_TEST_CHROMIUM to an installed Chromium executable"]
fn browser_frames_gesture_after_five_seconds_but_not_after_thirty() {
    let mut f = fixture(vec![("/canvas", CANVAS.into())], json!({}), true);
    let session = f.open("canvas")["session_id"].clone();
    let recent = f.capture(&session);
    thread::sleep(Duration::from_secs(6));
    assert_eq!(f.gesture(&recent, "board", "drag", drag_path()).0["ok"], true);
    let aged = f.capture(&session);
    thread::sleep(Duration::from_secs(31));
    assert_eq!(error_code(&f.gesture(&aged, "board", "drag", drag_path()).0), "E_STALE_STATE");
    assert!(f.page_text(&session).contains("Drag ended x=230 y=90"));
}
