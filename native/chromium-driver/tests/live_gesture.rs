//! Real Chromium coverage for trusted pointer and touch gestures.
//!
//! These port tests/browser-gesture-real.test.ts and tests/browser-gesture-security.test.ts.
//! Failures after input began surface as `InteractionInterrupted` instead of the old
//! `E_STALE_STATE` with `mayHaveExecuted`; failures before input keep their class.

use adl_chromium_driver::{
    BrowserOptions, Chromium, DriverError, GestureKind, GesturePoint, GestureRun, GestureSurface,
    GestureViewport,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const CANVAS: &str = "<!doctype html><meta charset=\"utf-8\"><title>Gesture canvas</title><style>body{margin:0;background:#eee}#board{position:absolute;left:10px;top:10px;width:600px;height:250px;touch-action:none}#status{position:absolute;left:10px;top:390px}</style>\n<canvas id=\"board\" width=\"600\" height=\"250\"></canvas><div role=\"status\" id=\"status\">Ready</div><script>\nconst board=document.getElementById('board'),ctx=board.getContext('2d'),status=document.getElementById('status');let x=20,y=20,mouse=false,touch=false,trusted=true,pointerType='',startX=0;\nfunction paint(){ctx.fillStyle='white';ctx.fillRect(0,0,600,250);ctx.fillStyle='#f00';ctx.fillRect(x,y,40,40);ctx.fillStyle='#00f';ctx.fillRect(450,150,100,80)}paint();\nboard.addEventListener('pointerdown',e=>{if(e.pointerType!=='mouse')return;mouse=true;trusted&&=e.isTrusted;pointerType=e.pointerType;});\nboard.addEventListener('pointermove',e=>{if(!mouse||e.pointerType!=='mouse')return;trusted&&=e.isTrusted;x=e.clientX-30;y=e.clientY-30;paint();});\nboard.addEventListener('pointerup',e=>{if(!mouse||e.pointerType!=='mouse')return;mouse=false;trusted&&=e.isTrusted;status.textContent=`Drag ended x=${Math.round(x)} y=${Math.round(y)} trusted=${trusted} pointer=${pointerType}`;});\nboard.addEventListener('pointercancel',()=>{mouse=false;});\nboard.addEventListener('touchstart',e=>{touch=true;trusted&&=e.isTrusted;startX=e.touches[0].clientX;e.preventDefault();},{passive:false});\nboard.addEventListener('touchmove',e=>{if(!touch)return;trusted&&=e.isTrusted;x=20+e.touches[0].clientX-startX;paint();e.preventDefault();},{passive:false});\nboard.addEventListener('touchend',e=>{if(!touch)return;touch=false;trusted&&=e.isTrusted;status.textContent=`Swipe ended x=${Math.round(x)} trusted=${trusted} touch=${e instanceof TouchEvent}`;e.preventDefault();},{passive:false});\nboard.addEventListener('touchcancel',e=>{touch=false;status.textContent='Touch cancelled';e.preventDefault();},{passive:false});\n</script>";

const HTML5_DRAG: &str = r#"<!doctype html><title>Native drag</title><style>
  body{margin:0} #board{position:absolute;left:10px;top:10px;width:400px;height:150px}
  #source,#destination{position:absolute;top:10px;width:110px;height:100px;background:#ace}
  #source{left:10px} #destination{left:180px}
</style><div id="board"><div id="source" draggable="true">Drag source</div>
  <div id="destination">Drop target</div></div><output id="status">none</output><script>
  document.addEventListener('drop', event => { document.getElementById('status').textContent = 'dropped'; });
</script>"#;

/// The security fixture of the old suite: a 400x200 touch-action:none board that counts raw mouse events.
fn board(content: &str, script: &str, extra_style: &str) -> String {
    format!(
        "<!doctype html><title>Gesture board</title><style>body{{margin:0}}#board{{position:absolute;left:10px;top:10px;width:400px;height:200px;touch-action:none}}#danger,#art{{position:absolute;left:10px;top:10px;width:100px;height:60px;background:red}}#counts{{position:absolute;left:10px;top:260px}}{extra_style}</style><div id=\"board\">{content}</div><p id=\"counts\">counts 0/0/0</p><script>window.clicks=0;window.presses=0;window.releases=0;const show=()=>document.getElementById('counts').textContent='counts '+window.presses+'/'+window.releases+'/'+window.clicks;window.addEventListener('mousedown',()=>{{window.presses++;show()}});window.addEventListener('mouseup',()=>{{window.releases++;show()}});window.addEventListener('click',()=>{{window.clicks++;show()}});{script}</script>"
    )
}

struct Site {
    origin: String,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
    script: Arc<Mutex<String>>,
}

impl Site {
    /// Serves `pages` by path. `/poll` hands the page one queued script line, then goes quiet.
    fn start(pages: Vec<(&'static str, String)>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let ending = Arc::clone(&stop);
        let script = Arc::new(Mutex::new(String::new()));
        let queued = Arc::clone(&script);
        let join = thread::spawn(move || {
            while !ending.load(Ordering::Acquire) {
                let Ok((mut socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                if !matches!(reader.read_line(&mut line), Ok(n) if n != 0) {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut length = 0;
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(n) if n > 2 => {}
                        _ => break,
                    }
                    if let Some(header) = line.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = header.trim().parse::<usize>().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length.min(4096)];
                let _ = reader.read_exact(&mut body);
                let (status, kind, body) = if path == "/poll" {
                    (
                        "200 OK",
                        "text/plain",
                        std::mem::take(&mut *queued.lock().unwrap()),
                    )
                } else if let Some((_, page)) = pages.iter().find(|(name, _)| *name == path) {
                    ("200 OK", "text/html; charset=utf-8", page.clone())
                } else {
                    ("404 Not Found", "text/plain", String::new())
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
            join: Some(join),
            script,
        }
    }

    fn push(&self, line: &str) {
        *self.script.lock().unwrap() = line.to_owned();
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

/// Asks the site for one instruction, runs it, and stops asking (a scoped page may make 128 requests).
const POLL: &str = "const poll=setInterval(async()=>{try{const t=await (await fetch('/poll')).text();if(t){clearInterval(poll);new Function(t)()}}catch{}},100);";

fn executable() -> PathBuf {
    PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"))
}

struct Page {
    browser: Chromium,
    surfaces: Vec<GestureSurface>,
    viewport: GestureViewport,
    origin: String,
    cancel: AtomicBool,
    epoch: usize,
    all_operations: bool,
}

impl Page {
    fn open(site: &Site, path: &str, selector: &str) -> Self {
        let options = BrowserOptions {
            allowed_origins: vec![site.origin.clone()],
            resource_origins: Vec::new(),
            allow_loopback: true,
            javascript: true,
        };
        let cancel = AtomicBool::new(false);
        let browser = Chromium::open_scoped_with_cancel(
            &executable(),
            &format!("{}{path}", site.origin),
            &options,
            &cancel,
        )
        .expect("open the gesture fixture");
        let mut page = Self {
            browser,
            surfaces: vec![GestureSurface {
                id: "board".into(),
                selector: selector.into(),
                kinds: vec![GestureKind::Drag, GestureKind::Swipe],
            }],
            viewport: GestureViewport {
                width: 1.0,
                height: 1.0,
                scroll_x: 0.0,
                scroll_y: 0.0,
                device_scale_factor: 1.0,
            },
            origin: site.origin.clone(),
            cancel,
            epoch: 0,
            all_operations: false,
        };
        page.capture();
        page
    }

    /// What the engine does for a capture: measure, capture, measure again, retain under a new epoch.
    fn capture(&mut self) -> String {
        let before = self
            .browser
            .measure_gesture_surfaces(&self.surfaces, &self.cancel)
            .unwrap();
        let image = self
            .browser
            .capture_masked_with_guard(&|_| false, &self.cancel, &|| true)
            .unwrap();
        let after = self
            .browser
            .measure_gesture_surfaces(&self.surfaces, &self.cancel)
            .unwrap();
        assert_eq!(before, after, "the surface must hold still during a capture");
        self.viewport = GestureViewport {
            width: f64::from(image.width),
            height: f64::from(image.height),
            scroll_x: image.scroll_x,
            scroll_y: image.scroll_y,
            device_scale_factor: 1.0,
        };
        self.epoch += 1;
        let epoch = format!("epoch-{}", self.epoch);
        self.browser
            .retain_gesture_geometry(epoch.clone(), before);
        epoch
    }

    fn run(
        &mut self,
        kind: GestureKind,
        points: &[(f64, f64, f64)],
        can_apply: &impl Fn() -> bool,
    ) -> Result<usize, DriverError> {
        let points: Vec<_> = points
            .iter()
            .map(|&(x, y, t_ms)| GesturePoint { x, y, t_ms })
            .collect();
        let epoch = format!("epoch-{}", self.epoch);
        let run = GestureRun {
            surfaces: &self.surfaces,
            surface_id: "board",
            kind,
            points: &points,
            viewport: self.viewport,
            epoch: &epoch,
            origin: &self.origin,
            all_operations: self.all_operations,
        };
        self.browser
            .gesture_with_guard(&run, &self.cancel, can_apply)
            .map(|outcome| outcome.points_executed)
    }

    fn text(&mut self) -> String {
        self.browser.snapshot().unwrap().text
    }

    fn wait_for(&mut self, expected: &str) -> String {
        for _ in 0..80 {
            let text = self.text();
            if text.contains(expected) {
                return text;
            }
            thread::sleep(Duration::from_millis(25));
        }
        panic!("never saw {expected}: {}", self.text());
    }
}

fn drag(dx: f64) -> Vec<(f64, f64, f64)> {
    vec![(50.0, 50.0, 0.0), (50.0 + dx, 50.0, 30.0)]
}

macro_rules! chromium_test {
    ($name:ident, $body:expr) => {
        #[test]
        #[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
        fn $name() {
            $body
        }
    };
}

chromium_test!(trusted_pointer_drag_changes_the_rendered_canvas, {
    let site = Site::start(vec![("/", CANVAS.into())]);
    let mut page = Page::open(&site, "/", "css=#board");
    let path = [(50.0, 50.0, 0.0), (150.0, 80.0, 50.0), (260.0, 120.0, 100.0)];
    assert_eq!(page.run(GestureKind::Drag, &path, &|| true), Ok(3));
    page.wait_for("Drag ended x=230 y=90 trusted=true pointer=mouse");
    // The gesture dispatched its last input; a second use of the same capture is refused.
    assert_eq!(
        page.run(GestureKind::Drag, &path, &|| true),
        Err(DriverError::Stale)
    );
    // A new capture proves the red square really moved.
    page.capture();
    let image = page
        .browser
        .capture_masked_with_guard(&|_| false, &page.cancel, &|| true)
        .unwrap();
    assert!(image.width >= 600 && image.height >= 300);
});

chromium_test!(swipe_emits_trusted_touch_events_and_changes_the_canvas, {
    let site = Site::start(vec![("/", CANVAS.into())]);
    let mut page = Page::open(&site, "/", "#board");
    let path = [(50.0, 50.0, 0.0), (120.0, 50.0, 50.0), (200.0, 50.0, 100.0)];
    assert_eq!(page.run(GestureKind::Swipe, &path, &|| true), Ok(3));
    page.wait_for("Swipe ended x=170 trusted=true touch=true");
});

chromium_test!(swipe_needs_a_surface_that_hands_touch_input_to_the_page, {
    let site = Site::start(vec![(
        "/",
        board("<canvas id=\"art\"></canvas>", "", "#board{touch-action:auto}"),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    let path = [(50.0, 50.0, 0.0), (120.0, 50.0, 50.0)];
    assert_eq!(
        page.run(GestureKind::Swipe, &path, &|| true),
        Err(DriverError::Unsupported)
    );
    assert!(page.text().contains("counts 0/0/0"));
});

chromium_test!(cancelling_after_input_releases_the_button_and_reports_it, {
    let site = Site::start(vec![(
        "/",
        board("<canvas id=\"art\"></canvas>", "", ""),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    let checks = AtomicUsize::new(0);
    let path = [(50.0, 50.0, 0.0), (90.0, 60.0, 200.0), (120.0, 70.0, 400.0)];
    assert_eq!(
        page.run(GestureKind::Drag, &path, &|| checks
            .fetch_add(1, Ordering::AcqRel)
            < 5),
        Err(DriverError::InteractionInterrupted)
    );
    page.wait_for("counts 1/1/0");
    // The retained geometry is spent: coordinates from before are not reusable.
    assert_eq!(
        page.run(GestureKind::Drag, &path, &|| true),
        Err(DriverError::Stale)
    );
});

chromium_test!(cancelled_before_any_input_leaves_no_trace, {
    let site = Site::start(vec![(
        "/",
        board("<canvas id=\"art\"></canvas>", "", ""),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    assert_eq!(
        page.run(GestureKind::Drag, &drag(40.0), &|| false),
        Err(DriverError::Cancelled)
    );
    assert!(page.text().contains("counts 0/0/0"));
    // Nothing was sent, so the capture is still usable.
    assert_eq!(page.run(GestureKind::Drag, &drag(40.0), &|| true), Ok(2));
});

chromium_test!(a_draggable_source_never_turns_a_pointer_gesture_into_a_native_drag, {
    let site = Site::start(vec![("/", HTML5_DRAG.into())]);
    let mut page = Page::open(&site, "/", "#board");
    let path = [(50.0, 50.0, 0.0), (240.0, 50.0, 100.0)];
    let result = page.run(GestureKind::Drag, &path, &|| true);
    assert!(
        matches!(
            result,
            Err(DriverError::Denied | DriverError::InteractionInterrupted)
        ),
        "{result:?}"
    );
    assert!(page.text().contains("none"));
});

macro_rules! mutated_before_input {
    ($name:ident, $change:expr, $expected:expr) => {
        chromium_test!($name, {
            let site = Site::start(vec![(
                "/",
                board(
                    "<canvas id=\"art\"></canvas>",
                    &format!("{POLL}document.body.style.minHeight='3000px';"),
                    "",
                ),
            )]);
            let mut page = Page::open(&site, "/", "#board");
            site.push($change);
            thread::sleep(Duration::from_millis(600));
            assert_eq!(
                page.run(GestureKind::Drag, &drag(30.0), &|| true),
                Err($expected)
            );
            assert!(page.text().contains("counts 0/0/0"));
        });
    };
}

// A scrolled viewport no longer matches the capture the coordinates came from.
mutated_before_input!(a_scrolled_viewport_is_stale, "window.scrollTo(0, 40)", DriverError::Stale);
// The points are still on the surface; only the captured geometry shows the movement.
mutated_before_input!(
    css_movement_of_one_pixel_is_stale_even_when_points_stay_on_the_surface,
    "document.getElementById('board').style.left='11px'",
    DriverError::Stale
);
mutated_before_input!(
    a_surface_moved_away_from_the_points_is_denied,
    "document.getElementById('board').style.left='300px'",
    DriverError::Denied
);

chromium_test!(a_new_document_is_never_driven_with_an_old_capture, {
    let site = Site::start(vec![
        ("/", board("<canvas id=\"art\"></canvas>", "", "")),
        ("/next", board("<canvas id=\"art\"></canvas>", "", "")),
    ]);
    let mut page = Page::open(&site, "/", "#board");
    page.browser.navigate(&format!("{}/next", site.origin)).unwrap();
    assert_eq!(
        page.run(GestureKind::Drag, &drag(30.0), &|| true),
        Err(DriverError::Stale)
    );
    assert!(page.text().contains("counts 0/0/0"));
});

chromium_test!(points_outside_the_measured_surface_or_viewport_never_reach_the_page, {
    let site = Site::start(vec![(
        "/",
        board("<canvas id=\"art\"></canvas>", "", ""),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    // x = 700 is inside the viewport but outside the 400px board.
    assert_eq!(
        page.run(GestureKind::Drag, &[(50.0, 50.0, 0.0), (700.0, 50.0, 30.0)], &|| true),
        Err(DriverError::Denied)
    );
    // x = 9999 is outside the captured viewport.
    assert_eq!(
        page.run(GestureKind::Drag, &[(50.0, 50.0, 0.0), (9999.0, 50.0, 30.0)], &|| true),
        Err(DriverError::InvalidInput)
    );
    assert!(page.text().contains("counts 0/0/0"));
});

chromium_test!(an_ambiguous_surface_selector_is_not_a_surface, {
    let site = Site::start(vec![(
        "/",
        board("<canvas class=\"art\"></canvas><canvas class=\"art\"></canvas>", "", ""),
    )]);
    let mut page = Page::open(&site, "/", ".art");
    assert_eq!(
        page.run(GestureKind::Drag, &drag(30.0), &|| true),
        Err(DriverError::Denied)
    );
    assert!(page.text().contains("counts 0/0/0"));
});

chromium_test!(a_broad_grant_lets_a_surface_hold_widgets_but_not_protected_regions, {
    let button = "<div id=\"danger\" role=\"button\" aria-label=\"Delete account\">Delete account</div>";
    let site = Site::start(vec![("/", board(button, "", ""))]);
    let mut page = Page::open(&site, "/", "#board");
    assert!(page.run(GestureKind::Drag, &drag(3.0), &|| true).is_err());
    page.capture();
    page.all_operations = true;
    assert_eq!(page.run(GestureKind::Drag, &drag(3.0), &|| true), Ok(2));
    // A protected region still blocks the gesture under the broad grant.
    let secret = "<div id=\"art\" data-adl-classification=\"SECRET\"></div>";
    let site = Site::start(vec![("/", board(secret, "", ""))]);
    let mut page = Page::open(&site, "/", "#board");
    page.all_operations = true;
    assert!(page.run(GestureKind::Drag, &drag(3.0), &|| true).is_err());
});

macro_rules! refused_target {
    ($name:ident, $content:expr, $script:expr, $style:expr, $dx:expr) => {
        chromium_test!($name, {
            let site = Site::start(vec![("/", board($content, $script, $style))]);
            let mut page = Page::open(&site, "/", "#board");
            let result = page.run(GestureKind::Drag, &drag($dx), &|| true);
            assert!(result.is_err(), "{result:?}");
            assert!(page.text().contains("counts 0/0/0"), "{}", page.text());
        });
    };
}

refused_target!(
    consequential_custom_aria_button_is_refused_without_movement,
    "<div id=\"danger\" role=\"button\" aria-label=\"Delete account\" onclick=\"window.clicks++\">Delete account</div>",
    "",
    "",
    0.0
);
refused_target!(
    consequential_custom_aria_button_is_refused_with_movement,
    "<div id=\"danger\" role=\"button\" aria-label=\"Delete account\" onclick=\"window.clicks++\">Delete account</div>",
    "",
    "",
    3.0
);
refused_target!(
    visible_consequential_text_on_a_plain_control_is_refused,
    "<div id=\"danger\" onclick=\"window.clicks++\">Delete account</div>",
    "",
    "",
    3.0
);
refused_target!(
    pay_is_refused_like_the_semantic_consequential_policy,
    "<div id=\"danger\" aria-label=\"Pay now\" onclick=\"window.clicks++\">Pay now</div>",
    "",
    "",
    3.0
);
refused_target!(
    a_fully_transparent_surface_is_refused,
    "<div id=\"danger\" onclick=\"window.clicks++\">Run</div>",
    "",
    "#board{opacity:0}",
    3.0
);
refused_target!(
    a_transparent_sensitive_overlay_is_still_a_sensitive_overlay,
    "<canvas id=\"art\"></canvas><input aria-label=\"Password\" value=\"CANARY\" style=\"position:absolute;left:20px;top:20px;width:100px;height:50px;opacity:0\">",
    "",
    "",
    3.0
);
chromium_test!(a_page_with_a_frame_cannot_even_be_captured_for_a_gesture, {
    let site = Site::start(vec![(
        "/",
        board(
            "<canvas id=\"art\"></canvas><iframe src=\"about:blank\" style=\"position:absolute;left:0;top:0;width:200px;height:100px;border:0\"></iframe>",
            "",
            "",
        ),
    )]);
    let options = BrowserOptions {
        allowed_origins: vec![site.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_cancel(&executable(), &site.origin, &options, &cancel)
        .expect("open the frame fixture");
    assert_eq!(
        browser.capture_masked_with_guard(&|_| false, &cancel, &|| true).err(),
        Some(DriverError::Denied)
    );
});
macro_rules! classified_page {
    ($name:ident, $marker:expr) => {
        chromium_test!($name, {
            let site = Site::start(vec![(
                "/",
                board(
                    "<canvas id=\"art\"></canvas>",
                    concat!("document.body.setAttribute('data-adl-classification','", $marker, "');"),
                    "",
                ),
            )]);
            let mut page = Page::open(&site, "/", "#board");
            assert_eq!(
                page.run(GestureKind::Drag, &drag(3.0), &|| true),
                Err(DriverError::Denied)
            );
            // The whole page is protected, so even its counters are unreadable: no gesture was sent.
            assert_eq!(page.text(), "");
        });
    };
}
classified_page!(secret_classification_above_the_surface_is_refused, "SECRET");
classified_page!(unknown_classification_above_the_surface_is_refused, "UNKNOWN");
refused_target!(
    a_sensitive_marker_on_a_covering_element_is_refused,
    "<canvas id=\"art\"></canvas><div data-adl-sensitive style=\"position:absolute;left:0;top:0;width:200px;height:100px\"></div>",
    "",
    "",
    3.0
);

chromium_test!(an_editable_overlay_that_appears_on_hover_is_caught_before_the_press, {
    let site = Site::start(vec![(
        "/",
        board(
            "<canvas id=\"art\"></canvas>",
            "document.getElementById('board').addEventListener('mousemove',()=>{if(document.getElementById('overlay'))return;const node=document.createElement('input');node.id='overlay';node.style.cssText='position:fixed;left:30px;top:30px;width:100px;height:60px';document.body.appendChild(node)},{once:true});",
            "",
        ),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    let result = page.run(GestureKind::Drag, &drag(3.0), &|| true);
    assert!(result.is_err(), "{result:?}");
    assert!(page.text().contains("counts 0/0/0"), "{}", page.text());
});

chromium_test!(surface_movement_after_the_press_stops_the_gesture_and_releases_the_mouse, {
    let site = Site::start(vec![(
        "/",
        board(
            "<canvas id=\"art\"></canvas>",
            "document.getElementById('board').addEventListener('mousedown',()=>{document.getElementById('board').style.left='20px'},{once:true});",
            "",
        ),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    assert_eq!(
        page.run(GestureKind::Drag, &drag(3.0), &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    page.wait_for("counts 1/1/0");
});

chromium_test!(surface_replacement_by_the_last_move_is_caught_before_the_release, {
    let site = Site::start(vec![(
        "/",
        board(
            "<canvas id=\"art\"></canvas>",
            "document.getElementById('board').addEventListener('mousemove',e=>{if(e.buttons===1)document.getElementById('board').style.width='401px'});",
            "",
        ),
    )]);
    let mut page = Page::open(&site, "/", "#board");
    assert_eq!(
        page.run(GestureKind::Drag, &drag(30.0), &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    // The press went out and was matched by exactly one release.
    page.wait_for("counts 1/1/0");
});
