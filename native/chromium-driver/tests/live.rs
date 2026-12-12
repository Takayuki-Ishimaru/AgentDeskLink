use adl_chromium_driver::{
    BrowserCapture, BrowserOptions, Chromium, ControlAccess, DriverError, FormField, LocatorRole,
    SemanticKind,
};
use base64::Engine;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[path = "support/live_scroll.rs"]
mod live_scroll;

#[path = "support/live_activation.rs"]
mod live_activation;
#[path = "support/live_focus_scopes.rs"]
mod live_focus_scopes;
#[path = "support/live_control_context.rs"]
mod live_control_context;
#[path = "support/live_history.rs"]
mod live_history;
#[path = "support/live_link_click.rs"]
mod live_link_click;
#[path = "support/live_press_hover.rs"]
mod live_press_hover;
#[path = "support/live_guarded_input.rs"]
mod live_guarded_input;

const INTERACTIVE: &str = r#"<!doctype html><title>DOM action fixture</title>
<p id="status">ready</p>
<label for="message">Message</label><input id="message" name="message" maxlength="80">
<button id="local" type="button">Local click</button>
<button id="escape" type="button">Change page address</button>
<button>Implicit submit</button>
<input aria-label="Read only" readonly>
<input aria-label="Hidden password" type="password">
<input aria-label="Private fill" autocomplete="one-time-code">
<input aria-label="Other input" placeholder="API Key">
<script>
  let clicks = 0, fills = 0;
  document.querySelector('#local').addEventListener('click', () => {
    status.textContent = 'clicks = ' + ++clicks + ', fills = ' + fills;
    fetch('/blocked-click', {method:'POST', body:'noise'}).catch(() => {});
  });
  document.querySelector('#message').addEventListener('input', event => {
    const input = event.target;
    status.textContent = 'clicks = ' + clicks + ', fills = ' + ++fills + ', length = ' + input.value.length;
    setTimeout(() => {
      fetch('/blocked-get?' + encodeURIComponent(input.value)).catch(() => {});
      fetch('/blocked-post', {method:'POST', body:input.value}).catch(() => {});
      const image = document.createElement('img');
      image.src = '/blocked-image?' + encodeURIComponent(input.value);
      document.body.append(image);
    }, 25);
  });
  document.querySelector('#escape').addEventListener('click', () => {
    history.replaceState(null, '', '/unexpected-address');
  });
  const status = document.querySelector('#status');
  HTMLElement.prototype.click = () => { throw Error('wrong world'); };
</script>"#;

const PAGE_POST: &str = r#"<!doctype html><title>Held JSON fixture</title>
<button id="save" type="button">Save record</button>
<button id="twice" type="button">Save two records</button>
<button id="later" type="button">Schedule record</button>
<button id="abort" type="button">Cancel transfer</button>
<p id="outcome">Ready</p>
<script>
  const send = signal => fetch('/save-held', {
    method: 'POST', headers: {'Content-Type':'application/json'},
    body: '{"note":"承認する"}', signal
  });
  const outcome = document.querySelector('#outcome');
  const report = request => request.then(response => response.text()).then(
    message => { outcome.textContent = message; },
    () => { outcome.textContent = 'renderer refused'; }
  );
  document.querySelector('#save').onclick = () => report(send());
  document.querySelector('#twice').onclick = () => { report(send()); report(send()); };
  document.querySelector('#later').onclick = () => {
    outcome.textContent = 'scheduled';
    setTimeout(() => report(send()), 60);
  };
  document.querySelector('#abort').onclick = () => {
    const controller = new AbortController();
    outcome.textContent = 'waiting to abort';
    send(controller.signal).catch(() => { outcome.textContent = 'renderer aborted'; });
    setTimeout(() => controller.abort(), 1000);
  };
</script>"#;

const MUTATING: &str = r#"<!doctype html><title>DOM freshness fixture</title>
<p id="status">waiting for updates</p>
<div id="target-box"><button id="underlay" type="button">Covered click</button></div>
<div id="masked"><button type="button">Masked click</button></div>
<div id="visibility"><button type="button">Hidden click</button></div>
<fieldset id="fieldset"><input aria-label="Fieldset fill"></fieldset>
<label id="current-label" for="rebound">Rebound label</label><input id="rebound">
<button id="replace" type="button">Replaced click</button>
<script>
  for (const button of document.querySelectorAll('button')) {
    button.onclick = () => { document.querySelector('#status').textContent = 'unexpected dispatch'; };
  }
  const timer = setInterval(async () => {
    if (await (await fetch('/switch')).text() !== 'on') return;
    clearInterval(timer);
    const rectangle = document.querySelector('#underlay').getBoundingClientRect();
    const overlay = document.createElement('div');
    overlay.style.cssText = 'position:fixed; z-index:3; background:transparent; width:' + rectangle.width +
      'px; height:' + rectangle.height + 'px; left:' + rectangle.x + 'px; top:' + rectangle.y + 'px';
    document.body.append(overlay);
    document.querySelector('#masked').setAttribute('data-adl-classification', 'secret');
    document.querySelector('#visibility').hidden = true;
    document.querySelector('#fieldset').disabled = true;
    const label = document.querySelector('#current-label');
    label.replaceWith(label.cloneNode(true));
    const button = document.querySelector('#replace');
    button.replaceWith(button.cloneNode(true));
    document.querySelector('#status').textContent = 'updated fixtures';
  }, 100);
</script>"#;

const TRUSTED_DRAG: &str = r#"<!doctype html><title>Trusted drag fixture</title>
<style>
  #source, #target { position: absolute; top: 20px; width: 110px; height: 100px; background: #ace; }
  #source { left: 20px } #target { left: 200px }
  output { position: absolute; top: 150px }
</style>
<div id="source" draggable="true">Observed source</div>
<div id="target" data-adl-drop-target>Observed target</div>
<output id="result">Ready</output>
<script>
  const source = document.querySelector('#source');
  const target = document.querySelector('#target');
  const trace = [];
  for (const type of ['dragstart', 'dragover', 'drop', 'dragend']) document.addEventListener(type, event => {
    if (event.type === 'dragstart' && event.target === source) {
      event.dataTransfer.setData('text/plain', 'owned by the fixture');
    }
    if (event.type === 'dragover' && event.target === target) {
      if (location.pathname !== '/drag-no-accept') event.preventDefault();
      if (location.pathname === '/drag-moved') target.style.width = '115px';
    }
    if (event.type === 'drop') {
      fetch('/forbidden-drag?payload=' + encodeURIComponent(event.dataTransfer.getData('text/plain'))).catch(() => {});
    }
    trace.push(event.type + ':' + event.target.id + ':' + event.isTrusted);
    if (event.type === 'drop') trace.push(event.dataTransfer.getData('text/plain'));
    document.querySelector('#result').textContent = trace.join(' ');
  });
</script>"#;

const TYPED_LOCATORS: &str = r#"<!doctype html><title>Typed locator fixture</title>
<button type="button">Save draft</button>
<button type="button" aria-label="Close dialog">X</button>
<label for="alias-field">Nickname</label><input id="alias-field" type="text" aria-label="Display name" value="SECRET_VALUE">
<input type="checkbox" aria-label="Enable sync">
<input type="checkbox" role="switch" aria-label="Turbo mode">
<select multiple aria-label="Fruit basket"><option>Mango</option><option>Papaya</option></select>
<button type="button" role="tab">Reports tab</button>
<button type="button">Duplicate action</button>
<button type="button" disabled>Duplicate action</button>
<span id="visible-caption">Referenced operation</span>
<button id="referenced-action" type="button" aria-labelledby="visible-caption">Act</button>
<span id="restricted-caption" data-adl-classification="secret">SECRET_CAPTION</span>
<button type="button" aria-labelledby="restricted-caption">Unresolved caption</button>
<p id="receipt">Waiting</p>
<button type="button" aria-label="BOUNDARY_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx">Oversized</button>
<div data-adl-sensitive><button type="button">SECRET_CONTROL</button></div>
<script>
  document.querySelector('#referenced-action').addEventListener('click', () => {
    document.querySelector('#receipt').textContent = 'Reference clicked';
  });
</script>
"#;

const TRUSTED_CLICK: &str = r#"<!doctype html><title>Trusted click fixture</title>
<style>#button{position:absolute;top:20px;left:20px;width:140px;height:50px}
  #inside{display:block} #status{position:absolute;top:105px}
  #overlay{position:absolute;top:20px;left:20px;width:140px;height:50px;z-index:1}</style>
<button id="button" type="button"><span id="inside">Click target</span></button>
<p id="status">Ready</p><p id="permissions"></p>
<script>
  const button=document.querySelector('#button'), status=document.querySelector('#status');
  let down=false, up=false, count=0;
  button.addEventListener('pointerdown', e=>{
    down=e.isTrusted;
    status.textContent='Original press='+down;
    if(location.pathname==='/click-replace') button.replaceWith(button.cloneNode(true));
  });
  document.addEventListener('pointerup', e=>{if(e.target.closest('#button')) up=e.isTrusted});
  document.addEventListener('click', e=>{
    if(!e.target.closest('#button')) return;
    status.textContent='Clicks='+ ++count+'; down='+down+'; up='+up+'; trusted='+e.isTrusted+'; leaf='+e.target.id;
    fetch('/blocked-click-read').catch(()=>{});
    fetch('/blocked-click-write',{method:'POST',body:'fixture'}).catch(()=>{});
  },true);
  if(location.pathname==='/click-overlay'){
    const overlay=document.createElement('div'); overlay.id='overlay'; document.body.append(overlay);
  }
  Promise.all(['clipboard-read','clipboard-write'].map(name=>navigator.permissions.query({name})))
    .then(results=>{document.querySelector('#permissions').textContent='Clipboard '+results.map(p=>p.state).join('/')});
</script>"#;

const CAPTURE: &str = r#"<!doctype html><title>Scoped browser capture</title>
<style>
  html, body {height:1200px;margin:0;background:#fff;color:#000}
  #public {position:fixed;left:20px;top:20px;width:40px;height:32px;background:#00cc00}
  #secret {position:absolute;left:160px;top:140px;width:48px;height:32px;background:#f00}
  input {position:absolute;left:250px;top:182px;width:94px;height:26px;background:#f00}
  #identifier {position:absolute;left:365px;top:230px;font:16px sans-serif}
  #unknown {position:absolute;left:520px;top:270px;width:48px;height:32px;background:#f00}
  #shadow-mount {position:absolute;left:160px;top:294px;width:48px}
  #state {position:absolute;left:20px;top:330px;margin:0}
</style>
<div id="public"></div>
<div id="secret" data-adl-sensitive>Secret</div>
<input value="LOCAL_CAPTURE_VALUE">
<span id="identifier">fixture@example.test</span>
<div id="unknown" data-adl-classification="UNKNOWN">Unknown</div>
<div id="shadow-mount"></div>
<p id="state">Before script</p>
<script>
  const output = document.querySelector('#state');
  document.querySelector('#shadow-mount').attachShadow({mode:'closed'}).innerHTML =
    '<span style="display:block;height:25px;background:red">Closed</span>';
  scrollTo(0,100);
  output.textContent = 'Ready to capture';
  const timer = setInterval(() => fetch('/switch').then(r => r.text()).then(text => {
    if(text === 'on') { clearInterval(timer); output.textContent = 'Script resumed'; }
  }).catch(() => {}), 250);
</script>"#;

const CAPTURE_SHADOW: &str = r#"<!doctype html><title>Unsupported visual effect</title>
<p>Usable after refusing capture</p>
<p data-adl-sensitive style="text-shadow:130px 40px 0 red">LOCAL_CAPTURE_SECRET</p>"#;

const CAPTURE_SPLIT: &str = r#"<!doctype html><title>Split address</title>
<div style="position:fixed;left:20px;top:20px;width:40px;height:32px;background:#00cc00"></div>
<p><span>fixture</span><span>@example.test</span></p>"#;

const FORM_CONTROLS: &str = r#"<!doctype html><title>Exact native form controls</title>
<style>.hidden-option {display:none}</style>
<label for="sync">Remember display</label><input id="sync" name="sync" type="checkbox">
<input id="private" type="checkbox" aria-label="Private control" data-adl-sensitive>
<label for="fruit">Fruit choice</label><select id="fruit" name="fruit">
  <option value="">None</option><optgroup label="Fruit">
    <option id="apple" value="apple">Apple</option><option>  Green   pear </option>
    <option disabled value="blocked">Unavailable</option>
    <option class="hidden-option" value="css-hidden">CSS hidden</option>
    <option data-adl-classification="UNKNOWN" value="private-choice">Private choice</option>
  </optgroup>
</select>
<select id="duplicate" aria-label="Repeated choice"><option value="same">One</option><option>same</option></select>
<select multiple aria-label="Multiple choices"><option>Unsupported choice</option></select>
<input type="radio" name="group" id="one" aria-label="First radio">
<input type="radio" name="group" id="two" aria-label="Second radio">
<p id="result">Ready to edit</p><p id="updates"></p>
<script>
  const result=document.querySelector('#result');
  const events=[];
  for(const type of ['input','change']) document.addEventListener(type,event=>{
    const target=event.target;
    const state=target instanceof HTMLSelectElement ? target.value : target.checked;
    events.push(type+'/'+target.id+'/'+state);
    result.textContent=events.join(', ');
    if(type==='input') {
      fetch('/blocked-control-read').catch(()=>{});
      fetch('/blocked-control-write',{method:'POST',body:'fixture'}).catch(()=>{});
      if(location.pathname==='/control-replace') target.replaceWith(target.cloneNode(true));
    }
  });
  if(location.pathname==='/control-option-swap') {
    const timer=setInterval(()=>fetch('/switch').then(r=>r.text()).then(text=>{
      if(text!=='on') return;
      clearInterval(timer);
      const candidate=document.querySelector('#apple');
      candidate.replaceWith(candidate.cloneNode(true));
      document.querySelector('#updates').textContent='Option was replaced';
    }),250);
  }
</script>"#;

fn many_options_page() -> String {
    let many: String = (0..150)
        .map(|index| {
            format!(
                "<option value=\"v{index}\"{}{}>候補{index}</option>",
                if index == 0 { " disabled" } else { "" },
                if index == 149 { " selected" } else { "" },
            )
        })
        .collect();
    let big: String = (0..600)
        .map(|index| format!("<option value=\"b{index}\">big{index}</option>"))
        .collect();
    format!(
        r#"<!doctype html><title>Many options</title>
<label for="many">Many choices</label><select id="many" name="many">{many}</select>
<label for="big">Big choices</label><select id="big" name="big">{big}</select>
<label for="mask">Masked choices</label><select id="mask" name="mask">
  <option>Blue</option><option data-adl-sensitive value="secret-value">Hidden choice</option>
  <optgroup label="Group" disabled><option>Grouped</option></optgroup></select>
<select multiple aria-label="Many multiple"><option selected>Alpha</option><option selected>Beta</option></select>
<p id="result">Ready</p><p id="updates"></p>
<script>
  document.addEventListener('change', event => {{
    document.querySelector('#result').textContent = 'change/' + event.target.id + '/' + event.target.value;
  }});
  if(location.pathname==='/many-options-swap') {{
    const timer=setInterval(()=>fetch('/switch').then(r=>r.text()).then(text=>{{
      if(text!=='on') return;
      clearInterval(timer);
      const candidate=document.querySelector('#many').options[130];
      candidate.replaceWith(candidate.cloneNode(true));
      document.querySelector('#updates').textContent='Option was replaced';
    }}),250);
  }}
</script>"#
    )
}

struct Fixture {
    origin: String,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    replace_link: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl Fixture {
    fn open() -> Self {
        Self::with_origins("", "")
    }

    fn with_origins(asset_origin: &str, redirect_origin: &str) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let active = format!(
            r#"<!doctype html><title>Script form</title>
<h1 id="heading">Initial</h1>
<a id="article" href="/second" onclick="fetch('/should-not-click')">Read <span>article</span><small hidden>LOCAL_HIDDEN_LABEL</small></a>
<a href="/redirect-cross" onclick="fetch('/should-not-click')">Cross-origin redirect</a>
<a href="{redirect_origin}/second">LOCAL_OTHER_ORIGIN</a>
<a href="/second" aria-disabled="true">LOCAL_DISABLED_LINK</a>
<a href="/second" style="opacity:0">LOCAL_TRANSPARENT_LINK</a>
<button id="wait-ready" type="button" disabled>Wait Ready</button>
<form id="main" name="forms" method="post" action="/send">
  <label for="question">Question</label><input id="question" name="q" value="before"><input type="hidden" name="marker" value="sealed">
  <input name="checkVisibility" value="unused" disabled><input name="action" value="unused" disabled>
  <button>Send</button>
</form>
<label>Comments<textarea name="comments">LOCAL_TEXTAREA_STATE</textarea></label>
<input type="password" name="LOCAL_PASSWORD" value="LOCAL_PASSWORD_STATE">
<fieldset disabled><input name="LOCAL_DISABLED"></fieldset>
<form name="querySelectorAll" data-adl-sensitive method="post" action="/send"><input name="SECRET_NAME"></form>
<form method="post" action="{asset_origin}/send"><input name="UNAPPROVED_NAME"></form>
<script src="{asset_origin}/script"></script>
<script>
  setTimeout(() => fetch('/data').then(r => r.text()).then(text => {{heading.textContent = text + heading.textContent}}), 10);
  fetch('/should-not-write', {{method:'POST', body:'unapproved'}}).catch(() => {{}});
  const timer = setInterval(() => fetch('/switch').then(r => r.text()).then(text => {{
    if (text === 'on') {{
      clearInterval(timer);
      const link = document.getElementById('article');
      link.replaceWith(link.cloneNode(true));
      document.getElementById('wait-ready').disabled = false;
      heading.textContent = 'Link replaced';
    }}
  }}), 250);
</script>"#
        );
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let replace_link = Arc::new(AtomicBool::new(false));
        let replacement = Arc::clone(&replace_link);
        let cross_redirect = format!("Location: {redirect_origin}/second\r\n");
        let many_options = many_options_page();
        let record = Arc::clone(&requests);
        let ending = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !ending.load(Ordering::Acquire) {
                let Ok((mut socket, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                // On Windows an accepted socket can inherit the listener's nonblocking mode.
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                if !matches!(reader.read_line(&mut line), Ok(n) if n != 0) {
                    continue;
                }
                let first = line.trim_end().to_owned();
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
                let mut body = vec![0; length.min(16 * 1024)];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let log = if body.is_empty() {
                    first.clone()
                } else {
                    format!("{first}\n{}", String::from_utf8_lossy(&body))
                };
                record.lock().unwrap().push(log);
                let (status, kind, extra, body) = if first.starts_with("GET /first ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        r#"<!doctype html><title>Scoped native page</title>
<h1>Visible article</h1><p>日本語の本文</p><div data-adl-sensitive>LOCAL_SENSITIVE</div>
<a href="/second">Second article</a>
<div data-adl-classification="secret"><span data-adl-classification="PUBLIC">LOCAL_SECRET</span></div>
<div data-adl-classification="unknown">LOCAL_UNKNOWN</div><div style="opacity:0"><b>LOCAL_TRANSPARENT</b></div>
<div style="display:none">LOCAL_HIDDEN</div><textarea>LOCAL_TEXTAREA</textarea><select><option>LOCAL_OPTION</option></select>
<iframe src="/private"></iframe><img src="/private"><script>document.title='JAVASCRIPT_EXECUTED';fetch('/private',{method:'POST'});</script>"#,
                    )
                } else if first.starts_with("GET /redirect ") {
                    ("302 Found", "text/html", "Location: /private\r\n", "")
                } else if first.starts_with("GET /redirect-cross ") {
                    ("302 Found", "text/html", cross_redirect.as_str(), "")
                } else if first.starts_with("GET /history-one ")
                    || first.starts_with("GET /history-one?")
                {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        "<h1>First history page</h1>",
                    )
                } else if first.starts_with("GET /history-two ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_history::SECOND,
                    )
                } else if first.starts_with("GET /history-three ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        "<h1>Third history page</h1>",
                    )
                } else if first.starts_with("GET /history-push ") {
                    ("200 OK", "text/html; charset=utf-8", "", live_history::PUSH)
                } else if first.starts_with("GET /history-redirectable ") {
                    if replacement.load(Ordering::Acquire) {
                        (
                            "302 Found",
                            "text/html",
                            "Location: /history-unexpected\r\n",
                            "",
                        )
                    } else {
                        (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "Permissions-Policy: unload=(self)\r\n",
                            live_history::UNCACHED,
                        )
                    }
                } else if first.starts_with("GET /history-slow ") {
                    if replacement.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(500));
                    }
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "Permissions-Policy: unload=(self)\r\n",
                        live_history::UNCACHED,
                    )
                } else if [
                    "GET /input-normal ",
                    "GET /input-retarget-hover ",
                    "GET /input-focus-change ",
                    "GET /input-covered ",
                    "GET /input-unfocused ",
                    "GET /input-key-options ",
                    "GET /input-link-overlay ",
                    "GET /input-link-retarget ",
                ]
                .iter()
                .any(|url| first.starts_with(url))
                {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_press_hover::FIXTURE,
                    )
                } else if first.starts_with("GET /guarded-frame ") {
                    ("200 OK", "text/html; charset=utf-8", "", live_guarded_input::FRAME)
                } else if first.starts_with("GET /guarded-") {
                    ("200 OK", "text/html; charset=utf-8", "", live_guarded_input::PAGE)
                } else if first.starts_with("GET /context-fixture ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_control_context::PAGE,
                    )
                } else if first.starts_with("GET /key-link-destination ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_activation::LINK_DESTINATION,
                    )
                } else if first.starts_with("GET /focus-fixture-") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_focus_scopes::PAGE,
                    )
                } else if first.starts_with("GET /key-fixture-") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_activation::PAGE,
                    )
                } else if first.starts_with("GET /link-click ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_link_click::SOURCE,
                    )
                } else if first.starts_with("GET /link-destination ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_link_click::DESTINATION,
                    )
                } else if first.starts_with("GET /switch ") {
                    let value = if replacement.load(Ordering::Acquire) {
                        "on"
                    } else {
                        "off"
                    };
                    ("200 OK", "text/plain", "", value)
                } else if first.starts_with("GET /second ") {
                    ("200 OK", "text/plain", "", "Second public document")
                } else if first.starts_with("GET /active ") {
                    ("200 OK", "text/html; charset=utf-8", "", active.as_str())
                } else if first.starts_with("GET /interactive ") {
                    ("200 OK", "text/html; charset=utf-8", "", INTERACTIVE)
                } else if first.starts_with("GET /held-post ") {
                    ("200 OK", "text/html; charset=utf-8", "", PAGE_POST)
                } else if first.starts_with("POST /save-held ") {
                    (
                        "200 OK",
                        "text/plain",
                        "",
                        "renderer received acknowledgement",
                    )
                } else if first.starts_with("GET /scroll ") {
                    (
                        "200 OK",
                        "text/html; charset=utf-8",
                        "",
                        live_scroll::SCROLL_PAGE,
                    )
                } else if first.starts_with("GET /mutating ") {
                    ("200 OK", "text/html; charset=utf-8", "", MUTATING)
                } else if ["GET /drag ", "GET /drag-moved ", "GET /drag-no-accept "]
                    .iter()
                    .any(|path| first.starts_with(path))
                {
                    ("200 OK", "text/html; charset=utf-8", "", TRUSTED_DRAG)
                } else if first.starts_with("GET /typed-locators ") {
                    ("200 OK", "text/html; charset=utf-8", "", TYPED_LOCATORS)
                } else if first.starts_with("GET /many-options ")
                    || first.starts_with("GET /many-options-swap ")
                {
                    ("200 OK", "text/html; charset=utf-8", "", many_options.as_str())
                } else if first.starts_with("GET /capture ") {
                    ("200 OK", "text/html; charset=utf-8", "", CAPTURE)
                } else if first.starts_with("GET /capture-shadow ") {
                    ("200 OK", "text/html; charset=utf-8", "", CAPTURE_SHADOW)
                } else if first.starts_with("GET /capture-split ") {
                    ("200 OK", "text/html; charset=utf-8", "", CAPTURE_SPLIT)
                } else if [
                    "GET /controls ",
                    "GET /control-replace ",
                    "GET /control-option-swap ",
                ]
                .iter()
                .any(|path| first.starts_with(path))
                {
                    ("200 OK", "text/html; charset=utf-8", "", FORM_CONTROLS)
                } else if [
                    "GET /click-normal ",
                    "GET /click-replace ",
                    "GET /click-overlay ",
                ]
                .iter()
                .any(|path| first.starts_with(path))
                {
                    ("200 OK", "text/html; charset=utf-8", "", TRUSTED_CLICK)
                } else if first.starts_with("GET /data ") {
                    ("200 OK", "text/plain", "", "Fetched ")
                } else if first.starts_with("GET /script ") {
                    (
                        "200 OK",
                        "text/javascript",
                        "",
                        "heading.textContent = 'Script result'",
                    )
                } else if first.starts_with("POST /send ") {
                    (
                        "303 See Other",
                        "text/plain",
                        "Location: /should-not-follow\r\n",
                        "",
                    )
                } else {
                    ("404 Not Found", "text/plain", "", "Unmanaged request")
                };
                let _ = write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self {
            origin,
            requests,
            stop,
            replace_link,
            join: Some(join),
        }
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn scoped_page_post_is_held_released_once_and_delivered_to_the_renderer() {
    let fixture = Fixture::open();
    let executable = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_cancel(
        &executable,
        &format!("{}/held-post", fixture.origin),
        &options,
        &cancel,
    )
    .unwrap();
    let reference = |browser: &mut Chromium, label: &str| {
        browser
            .observe_semantics_with_cancel(&cancel)
            .unwrap()
            .elements
            .into_iter()
            .find(|element| element.label == label)
            .unwrap()
            .reference
    };
    let posts = || {
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.starts_with("POST "))
            .cloned()
            .collect::<Vec<_>>()
    };
    let ordinary = reference(&mut browser, "Save record");
    browser
        .click_observed_with_guard(&ordinary, &cancel, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "renderer refused");
    assert!(posts().is_empty());

    let save = reference(&mut browser, "Save record");
    let preview = browser
        .click_observed_for_page_write(&save, &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the request was captured");
    assert_eq!(preview.destination.path(), "/save-held");
    assert_eq!(preview.body_bytes, r#"{"note":"承認する"}"#.len());
    assert!(posts().is_empty());
    let deadline = Instant::now() + Duration::from_secs(15);
    assert_eq!(
        browser
            .submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true)
            .unwrap(),
        200
    );
    wait_for_text(&mut browser, "renderer received acknowledgement");
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &|| true),
        Err(DriverError::Stale)
    );
    assert_eq!(
        posts(),
        ["POST /save-held HTTP/1.1\n{\"note\":\"承認する\"}"]
    );

    let twice = reference(&mut browser, "Save two records");
    assert!(
        browser
            .click_observed_for_page_write(&twice, &cancel, &|_| true, &|| true)
            .unwrap()
            .is_none()
    );
    wait_for_text(&mut browser, "renderer refused");
    assert_eq!(posts().len(), 1);

    let later = reference(&mut browser, "Schedule record");
    assert!(
        browser
            .click_observed_for_page_write(&later, &cancel, &|_| true, &|| true)
            .unwrap()
            .is_none()
    );
    wait_for_text(&mut browser, "renderer refused");
    assert_eq!(posts().len(), 1);

    let abort = reference(&mut browser, "Cancel transfer");
    let preview = browser
        .click_observed_for_page_write(&abort, &cancel, &|_| true, &|| true)
        .unwrap()
        .expect("the request was captured before abort");
    let checks = std::cell::Cell::new(0);
    let authorize = || {
        checks.set(checks.get() + 1);
        if checks.get() == 2 {
            // The connector reached the first-write guard. Leave enough time
            // for the renderer to cancel while its POST is still paused.
            thread::sleep(Duration::from_millis(1600));
        }
        true
    };
    assert_eq!(
        browser.submit_page_write_with_guard(preview.binding, &cancel, deadline, &authorize),
        Err(DriverError::Stale),
    );
    assert_eq!(checks.get(), 2);
    wait_for_text(&mut browser, "renderer aborted");
    assert_eq!(posts().len(), 1);
}

fn wait_for_text(browser: &mut Chromium, text: &str) {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let snapshot = browser.snapshot().expect("read the live Chromium fixture");
        if snapshot.text.contains(text) {
            return;
        }
        assert!(
            Instant::now() < until,
            "fixture did not render {text:?}: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn exact_dom_actions_keep_page_initiated_traffic_closed() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_cancel(
        &executable,
        &format!("{}/interactive", fixture.origin),
        &options,
        &cancel,
    )
    .unwrap();
    let snapshot = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let lookup = |label| {
        snapshot
            .elements
            .iter()
            .find(|element| element.label == label)
            .unwrap()
    };
    let click = lookup("Local click");
    let fill = lookup("Message");
    assert!(click.can_click);
    assert!(fill.can_fill);
    assert!(!lookup("Implicit submit").can_click);
    assert!(!lookup("Read only").can_fill);
    assert_eq!(
        browser.fill_observed_with_guard(
            &lookup("Other input").reference,
            "never entered",
            &cancel,
            &|| true
        ),
        Err(DriverError::Stale)
    );
    assert!(
        !snapshot
            .elements
            .iter()
            .any(|element| ["Hidden password", "Private fill"].contains(&element.label.as_str()))
    );
    assert_eq!(
        browser.click_observed_with_guard(&click.reference, &cancel, &|| false),
        Err(DriverError::Cancelled)
    );
    assert_eq!(
        browser.fill_observed_with_guard(&fill.reference, "bad\0text", &cancel, &|| true),
        Err(DriverError::InvalidInput)
    );
    assert_eq!(
        browser.fill_observed_with_guard(&fill.reference, "line\nbreak", &cancel, &|| true),
        Err(DriverError::InvalidInput)
    );
    browser
        .fill_observed_with_guard(&fill.reference, "plain fixture value", &cancel, &|| true)
        .unwrap();
    assert_eq!(
        browser.click_observed_with_guard(&click.reference, &cancel, &|| true),
        Err(DriverError::Stale)
    );
    wait_for_text(&mut browser, "clicks = 0, fills = 1, length = 19");
    let snapshot = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let click = snapshot
        .elements
        .iter()
        .find(|element| element.label == "Local click")
        .unwrap();
    browser
        .click_observed_with_guard(&click.reference, &cancel, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "clicks = 1, fills = 1");
    let snapshot = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let escape = snapshot
        .elements
        .iter()
        .find(|element| element.label == "Change page address")
        .unwrap();
    assert_eq!(
        browser.click_observed_with_guard(&escape.reference, &cancel, &|| true),
        Err(DriverError::InteractionUncertain)
    );
    assert!(browser.snapshot().is_err());
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.as_str() != "GET /favicon.ico HTTP/1.1")
            .collect::<Vec<_>>(),
        &["GET /interactive HTTP/1.1"]
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn exact_dom_actions_reject_live_overlay_and_changed_identity() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_cancel(
        &executable,
        &format!("{}/mutating", fixture.origin),
        &options,
        &cancel,
    )
    .unwrap();
    let snapshot = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let lookup = |label| {
        &snapshot
            .elements
            .iter()
            .find(|element| element.label == label)
            .unwrap()
            .reference
    };
    fixture.replace_link.store(true, Ordering::Release);
    wait_for_text(&mut browser, "updated fixtures");
    for label in [
        "Covered click",
        "Masked click",
        "Hidden click",
        "Replaced click",
    ] {
        assert_eq!(
            browser.click_observed_with_guard(lookup(label), &cancel, &|| true),
            Err(DriverError::Stale),
            "{label}"
        );
    }
    for label in ["Fieldset fill", "Rebound label"] {
        assert_eq!(
            browser.fill_observed_with_guard(lookup(label), "unused", &cancel, &|| true),
            Err(DriverError::Stale),
            "{label}"
        );
    }
    assert!(
        !browser
            .snapshot()
            .unwrap()
            .text
            .contains("unexpected dispatch")
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn html5_drag_dispatches_the_trusted_drop_and_rejects_a_moved_destination() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_trusted_drag(
        &executable,
        &format!("{}/drag", fixture.origin),
        &options,
        &cancel,
    )
    .unwrap();
    let endpoints = |browser: &mut Chromium| {
        let snapshot = browser.observe_semantics_with_cancel(&cancel).unwrap();
        let source = snapshot
            .elements
            .iter()
            .find(|node| node.drag_source)
            .unwrap();
        let target = snapshot
            .elements
            .iter()
            .find(|node| node.drop_target)
            .unwrap();
        assert_eq!(source.label, "Observed source");
        assert_eq!(target.label, "Observed target");
        (source.reference.clone(), target.reference.clone())
    };
    let (source, target) = endpoints(&mut browser);
    assert_eq!(
        browser.drag_observed_with_guard(&source, &target, &cancel, &|| false),
        Err(DriverError::Cancelled)
    );
    assert!(browser.snapshot().unwrap().text.contains("Ready"));
    browser
        .drag_observed_with_guard(&source, &target, &cancel, &|| true)
        .unwrap();
    let observed = browser.snapshot().unwrap().text;
    let over = observed.find("dragover:target:true").expect(&observed);
    let drop = observed.find("drop:target:true").expect(&observed);
    assert!(over < drop, "{observed}");
    assert_eq!(
        observed.matches("drop:target:true").count(),
        1,
        "{observed}"
    );
    assert!(
        observed.contains("owned by the fixture dragend:source:true"),
        "{observed}"
    );
    assert_eq!(
        browser.drag_observed_with_guard(&source, &target, &cancel, &|| true),
        Err(DriverError::Stale)
    );

    browser
        .navigate(&format!("{}/drag", fixture.origin))
        .unwrap();
    let (source, target) = endpoints(&mut browser);
    let permission_checks = AtomicUsize::new(0);
    assert_eq!(
        browser.drag_observed_with_guard(&source, &target, &cancel, &|| {
            permission_checks.fetch_add(1, Ordering::AcqRel) < 3
        }),
        Err(DriverError::InteractionInterrupted)
    );
    assert!(!browser.snapshot().unwrap().text.contains("drop:target:"));

    browser
        .navigate(&format!("{}/drag-moved", fixture.origin))
        .unwrap();
    let (source, target) = endpoints(&mut browser);
    assert_eq!(
        browser.drag_observed_with_guard(&source, &target, &cancel, &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    let observed = browser.snapshot().unwrap().text;
    assert!(observed.contains("dragover:target:true"), "{observed}");
    assert!(observed.contains("dragend:source:true"), "{observed}");
    assert!(!observed.contains("drop:target:"), "{observed}");

    browser
        .navigate(&format!("{}/drag-no-accept", fixture.origin))
        .unwrap();
    let (source, target) = endpoints(&mut browser);
    assert_eq!(
        browser.drag_observed_with_guard(&source, &target, &cancel, &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    let observed = browser.snapshot().unwrap().text;
    assert!(observed.contains("dragover:target:true"), "{observed}");
    assert!(!observed.contains("drop:target:"), "{observed}");
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("forbidden-drag"))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn runs_scoped_javascript_and_sends_exactly_one_current_approved_form() {
    let exe = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    let assets = Fixture::open();
    let redirected = Fixture::open();
    let fixture = Fixture::with_origins(&assets.origin, &redirected.origin);
    let first = format!("{}/active", fixture.origin);
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone(), redirected.origin.clone()],
        resource_origins: vec![assets.origin.clone()],
        allow_loopback: true,
        javascript: true,
    };
    let no_cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_cancel(&exe, &first, &options, &no_cancel)
        .unwrap_or_else(|error| {
            panic!(
                "start scoped Chromium: {error:?}; fixture requests: {:?}",
                *fixture.requests.lock().unwrap()
            )
        });
    wait_for_text(&mut browser, "Fetched Script result");
    let forms = browser.list_forms_with_cancel(&no_cancel).unwrap();
    assert_eq!(forms.len(), 1, "{forms:?}");
    assert_eq!(forms[0].fields, ["q"]);
    let fields = [FormField {
        name: "q".into(),
        value: "snow + sun".into(),
    }];
    let first_preview = browser
        .prepare_form_with_cancel(&forms[0].selector, &fields, &no_cancel)
        .unwrap();
    assert_eq!(first_preview.fields[1].value, "[hidden]");
    assert_eq!(
        browser
            .submit_form_with_deadline(first_preview.token, &no_cancel, Instant::now())
            .err(),
        Some(DriverError::Stale)
    );
    let second_preview = browser
        .prepare_form_with_cancel("#main", &fields, &no_cancel)
        .unwrap();
    let cancel = AtomicBool::new(true);
    assert_eq!(
        browser
            .submit_form_with_cancel(second_preview.token, &cancel)
            .err(),
        Some(DriverError::Cancelled)
    );
    let denied_preview = browser
        .prepare_form_with_cancel("#main", &fields, &no_cancel)
        .unwrap();
    let checked = AtomicUsize::new(0);
    let authorize = || {
        checked.fetch_add(1, Ordering::Relaxed);
        false
    };
    assert_eq!(
        browser
            .submit_form_with_guard(
                denied_preview.token,
                &no_cancel,
                Instant::now() + Duration::from_secs(5),
                &authorize
            )
            .err(),
        Some(DriverError::Denied)
    );
    assert_eq!(checked.load(Ordering::Relaxed), 1);
    let final_preview = browser
        .prepare_form_with_cancel("#main", &fields, &no_cancel)
        .unwrap();
    let sent = browser
        .submit_form_with_cancel(final_preview.token, &no_cancel)
        .unwrap();
    assert_eq!(sent.status, 303);
    assert_eq!(sent.url, format!("{}/send", fixture.origin));
    assert_eq!(
        browser
            .submit_form_with_cancel(final_preview.token, &no_cancel)
            .err(),
        Some(DriverError::Stale)
    );
    assert_eq!(
        browser.navigate(&format!("{}/script", assets.origin)),
        Err(DriverError::Denied)
    );
    let semantics = browser.observe_semantics_with_cancel(&no_cancel).unwrap();
    assert_eq!(semantics.url, first);
    assert!(!semantics.truncated);
    assert!(
        !semantics
            .elements
            .iter()
            .any(|item| item.label == "Wait Ready")
    );
    let check_ready = |browser: &mut Chromium, enabled| {
        let view = browser
            .peek_semantics_until(Instant::now() + Duration::from_secs(5), &no_cancel)
            .unwrap();
        let item = view
            .elements
            .iter()
            .find(|item| item.label == "Wait Ready")
            .unwrap();
        assert_eq!(item.enabled, enabled);
        assert!(
            item.reference.is_empty(),
            "peek must never issue an action reference"
        );
    };
    check_ready(&mut browser, false);
    assert_eq!(
        browser
            .peek_semantics_until(Instant::now(), &no_cancel)
            .err(),
        Some(DriverError::Timeout)
    );
    assert_eq!(
        browser
            .peek_semantics_until(Instant::now() + Duration::from_secs(1), &cancel)
            .err(),
        Some(DriverError::Cancelled)
    );
    assert_eq!(
        semantics
            .elements
            .iter()
            .find(|item| item.field_name.as_deref() == Some("q"))
            .unwrap()
            .label,
        "Question"
    );
    assert!(
        semantics
            .elements
            .iter()
            .any(|item| item.kind == SemanticKind::Textarea && item.label == "Comments")
    );
    let serialized = serde_json::to_string(&semantics).unwrap();
    assert!(
        !serialized.contains("LOCAL_")
            && !serialized.contains("SECRET_NAME")
            && !serialized.contains("before")
    );
    let button = semantics
        .elements
        .iter()
        .find(|item| item.kind == SemanticKind::Button)
        .unwrap();
    assert_eq!(
        browser.navigate_target_with_cancel(&button.reference, &no_cancel),
        Err(DriverError::Unsupported)
    );
    let observed = semantics
        .elements
        .iter()
        .find(|item| item.label == "Read article")
        .unwrap();
    assert_eq!(observed.kind, SemanticKind::Link);
    assert_eq!(
        observed.target_url.as_deref(),
        Some(format!("{}/second", fixture.origin).as_str())
    );
    assert_eq!(
        browser.navigate_target_with_cancel(&observed.reference, &cancel),
        Err(DriverError::Cancelled)
    );
    let repeated = browser.observe_semantics_with_cancel(&no_cancel).unwrap();
    assert!(
        repeated
            .elements
            .iter()
            .any(|item| item.reference == observed.reference)
    );
    fixture.replace_link.store(true, Ordering::Release);
    wait_for_text(&mut browser, "Link replaced");
    check_ready(&mut browser, true);
    assert_eq!(
        browser.navigate_target_with_cancel(&observed.reference, &no_cancel),
        Err(DriverError::Stale)
    );
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.starts_with("GET /second "))
    );
    let refreshed = browser.observe_semantics_with_cancel(&no_cancel).unwrap();
    let replacement = refreshed
        .elements
        .iter()
        .find(|item| item.label == "Read article")
        .unwrap();
    assert_ne!(replacement.reference, observed.reference);
    let redirect = refreshed
        .elements
        .iter()
        .find(|item| item.label == "Cross-origin redirect")
        .unwrap();
    assert_eq!(
        browser.navigate_target_with_cancel(&redirect.reference, &no_cancel),
        Err(DriverError::Denied)
    );
    assert!(redirected.requests.lock().unwrap().is_empty());
    browser.close();
    assert_eq!(*assets.requests.lock().unwrap(), ["GET /script HTTP/1.1"]);
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.starts_with("POST "))
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["POST /send HTTP/1.1\nq=snow+%2B+sun&marker=sealed"]
    );
    assert!(
        !requests
            .iter()
            .any(|request| request.contains("/should-not-"))
    );
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.join.take().unwrap().join().unwrap();
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn opens_reads_navigates_and_rejects_unmanaged_network_without_node() {
    let exe = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").expect("ADL_TEST_CHROMIUM"));
    let fixture = Fixture::open();
    let denied = Fixture::open();
    let first = format!("{}/first", fixture.origin);
    let mut browser = Chromium::open(&exe, &first).unwrap_or_else(|error| {
        panic!(
            "start and load native Chromium: {error:?}; fixture requests: {:?}",
            *fixture.requests.lock().unwrap()
        )
    });
    let snapshot = browser.snapshot().expect("read native DOM snapshot");
    assert_eq!(snapshot.url, first);
    assert_eq!(snapshot.status, 200);
    assert_eq!(snapshot.title, "Scoped native page");
    assert!(snapshot.text.contains("Visible article"), "{snapshot:?}");
    assert!(snapshot.text.contains("日本語の本文"), "{snapshot:?}");
    assert!(!snapshot.text.contains("LOCAL_"), "{snapshot:?}");
    assert_eq!(
        browser.navigate(&format!("{}/private", denied.origin)),
        Err(DriverError::Denied)
    );
    assert_eq!(
        browser.navigate(&format!("{}/redirect", fixture.origin)),
        Err(DriverError::Denied)
    );
    let cancel = AtomicBool::new(true);
    assert_eq!(
        browser.navigate_with_cancel(&first, &cancel),
        Err(DriverError::Cancelled)
    );
    assert_eq!(
        browser.snapshot_with_cancel(&cancel).err(),
        Some(DriverError::Cancelled)
    );
    assert_eq!(browser.snapshot().unwrap().url, first);
    let targets = browser
        .observe_semantics_with_cancel(&AtomicBool::new(false))
        .unwrap();
    let link = targets
        .elements
        .iter()
        .find(|item| item.label == "Second article")
        .unwrap();
    browser
        .navigate_target_with_cancel(&link.reference, &AtomicBool::new(false))
        .unwrap_or_else(|error| {
            panic!(
                "same-origin semantic navigation: {error:?}; fixture requests: {:?}",
                *fixture.requests.lock().unwrap()
            )
        });
    assert!(
        browser
            .snapshot()
            .unwrap()
            .text
            .contains("Second public document")
    );
    assert_eq!(
        browser.navigate_target_with_cancel(&link.reference, &cancel),
        Err(DriverError::Cancelled)
    );
    assert_eq!(
        browser.navigate_target_with_cancel(&link.reference, &AtomicBool::new(false)),
        Err(DriverError::Stale)
    );
    browser.close();
    browser.close();
    assert!(browser.snapshot().is_err());
    assert!(denied.requests.lock().unwrap().is_empty());
    assert_eq!(
        *fixture.requests.lock().unwrap(),
        [
            "GET /first HTTP/1.1",
            "GET /redirect HTTP/1.1",
            "GET /second HTTP/1.1"
        ]
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn typed_locators_capture_visible_standard_roles_and_bounded_labels() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let mut browser = Chromium::open_scoped_with_cancel(
        &executable,
        &format!("{}/typed-locators", fixture.origin),
        &options,
        &cancel,
    )
    .unwrap();
    let snapshot = browser
        .observe_locator_candidates_with_cancel(&cancel)
        .unwrap();
    let named = |name: &str| {
        snapshot
            .elements
            .iter()
            .filter(|element| element.locator_name.as_deref() == Some(name))
            .collect::<Vec<_>>()
    };
    let one = |name: &str| {
        let found = named(name);
        assert_eq!(
            found.len(),
            1,
            "expected exactly one locator named {name:?}"
        );
        found[0]
    };

    let own_text = one("Save draft");
    assert!(matches!(own_text.kind, SemanticKind::Button));
    assert_eq!(own_text.locator_role, Some(LocatorRole::Button));
    assert!(own_text.locator_labels.is_empty());
    assert!(own_text.can_click);

    let close = one("Close dialog");
    assert_eq!(close.locator_role, Some(LocatorRole::Button));
    assert_eq!(close.label, "Close dialog");
    assert_eq!(close.locator_labels, ["Close dialog".to_owned()]);

    let alias = one("Display name");
    assert!(matches!(alias.kind, SemanticKind::Input));
    assert_eq!(alias.input_type.as_deref(), Some("text"));
    assert_eq!(alias.locator_role, Some(LocatorRole::Textbox));
    assert_eq!(
        alias.locator_labels,
        ["Display name".to_owned(), "Nickname".to_owned()]
    );
    assert!(alias.can_fill);

    assert_eq!(one("Enable sync").locator_role, Some(LocatorRole::Checkbox));
    assert_eq!(one("Turbo mode").locator_role, Some(LocatorRole::Switch));
    let listbox = one("Fruit basket");
    assert!(matches!(listbox.kind, SemanticKind::Select));
    assert_eq!(listbox.locator_role, Some(LocatorRole::Listbox));

    let duplicates = named("Duplicate action");
    assert_eq!(duplicates.len(), 2);
    assert_ne!(duplicates[0].reference, duplicates[1].reference);
    assert_eq!(duplicates.iter().filter(|node| node.enabled).count(), 1);

    let referenced = one("Referenced operation");
    assert_eq!(referenced.locator_role, Some(LocatorRole::Button));
    assert_eq!(referenced.locator_labels, ["Referenced operation"]);
    assert!(referenced.can_click);
    assert!(named("SECRET_CAPTION").is_empty());
    assert!(named("Unresolved caption").is_empty());

    let tab = one("Reports tab");
    assert!(matches!(tab.kind, SemanticKind::Button));
    assert_eq!(tab.locator_role, None);

    let oversized = snapshot
        .elements
        .iter()
        .find(|element| element.label == format!("BOUNDARY_{}", "x".repeat(151)))
        .expect("oversized aria-label control stays visible with a bounded label");
    assert_eq!(oversized.locator_role, Some(LocatorRole::Button));
    assert_eq!(oversized.locator_name, None);
    assert!(oversized.locator_labels.is_empty());

    assert!(
        !snapshot
            .elements
            .iter()
            .any(|element| element.label == "SECRET_CONTROL")
    );
    for element in &snapshot.elements {
        for alias in element
            .locator_name
            .iter()
            .chain(element.locator_labels.iter())
        {
            assert!(
                !alias.contains("SECRET"),
                "secret leaked into a locator alias: {alias}"
            );
        }
    }
    browser
        .click_observed_with_guard(&referenced.reference, &cancel, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "Reference clicked");
    browser.close();
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn published_check_and_select_apply_exact_native_state_changes() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let url = |path| format!("{}/{path}", fixture.origin);
    let open = |path| {
        Chromium::open_scoped_with_cancel(&executable, &url(path), &options, &cancel).unwrap()
    };
    let read = |browser: &mut Chromium, label| {
        browser
            .observe_semantics_with_cancel(&cancel)
            .unwrap()
            .elements
            .into_iter()
            .find(|element| element.label == label)
            .unwrap()
    };
    let allow = |_: ControlAccess<'_>| true;
    let denied = |_: ControlAccess<'_>| false;
    let apply = || true;

    let mut swapped = open("control-option-swap");
    let initial = read(&mut swapped, "Fruit choice");
    fixture.replace_link.store(true, Ordering::Release);
    wait_for_text(&mut swapped, "Option was replaced");
    assert_eq!(
        swapped.select_observed_with_guard(&initial.reference, "Apple", &cancel, &allow, &apply),
        Err(DriverError::Stale)
    );
    assert!(swapped.snapshot().unwrap().text.contains("Ready to edit"));
    swapped.close();

    let mut browser = open("controls");
    let snapshot = browser.observe_semantics_with_cancel(&cancel).unwrap();
    assert!(
        !snapshot
            .elements
            .iter()
            .any(|element| element.label == "Private control")
    );
    let fruit = read(&mut browser, "Fruit choice");
    assert!(fruit.can_select);
    assert_eq!(
        fruit
            .options
            .iter()
            .map(|option| (option.value.as_str(), option.label.as_str()))
            .collect::<Vec<_>>(),
        [
            ("", "None"),
            ("apple", "Apple"),
            ("Green pear", "Green pear")
        ]
    );
    let duplicate = read(&mut browser, "Repeated choice");
    assert_eq!(
        browser.select_observed_with_guard(&duplicate.reference, "same", &cancel, &allow, &apply),
        Err(DriverError::InvalidInput)
    );
    let multiple = read(&mut browser, "Multiple choices");
    assert!(!multiple.can_select && multiple.options.is_empty());
    assert_eq!(
        browser.select_observed_with_guard(
            &multiple.reference,
            "Unsupported choice",
            &cancel,
            &allow,
            &apply
        ),
        Err(DriverError::Unsupported)
    );
    let checkbox = read(&mut browser, "Remember display");
    assert!(checkbox.can_check);
    assert_eq!(checkbox.checked, Some(false));
    assert_eq!(
        browser.check_observed_with_guard(&checkbox.reference, true, &cancel, &denied, &apply),
        Err(DriverError::Denied)
    );
    assert_eq!(
        browser.check_observed_with_guard(&checkbox.reference, true, &cancel, &allow, &|| false),
        Err(DriverError::Cancelled)
    );
    browser
        .check_observed_with_guard(&checkbox.reference, false, &cancel, &allow, &apply)
        .unwrap();
    assert!(browser.snapshot().unwrap().text.contains("Ready to edit"));
    let checkbox = read(&mut browser, "Remember display");
    let access = |fact: ControlAccess<'_>| {
        fact.label == "Remember display" && fact.field_name == Some("sync") && fact.option.is_none()
    };
    browser
        .check_observed_with_guard(&checkbox.reference, true, &cancel, &access, &apply)
        .unwrap();
    wait_for_text(&mut browser, "input/sync/true, change/sync/true");
    assert_eq!(
        browser.check_observed_with_guard(&checkbox.reference, false, &cancel, &allow, &apply),
        Err(DriverError::Stale)
    );
    let now = read(&mut browser, "Remember display");
    assert_eq!(now.checked, Some(true));
    browser
        .check_observed_with_guard(&now.reference, false, &cancel, &access, &apply)
        .unwrap();
    wait_for_text(&mut browser, "input/sync/false, change/sync/false");

    let fruit = read(&mut browser, "Fruit choice");
    let exact = |fact: ControlAccess<'_>| {
        fact.label == "Fruit choice"
            && fact.field_name == Some("fruit")
            && fact
                .option
                .is_some_and(|option| option.label == "Apple" && option.value == "apple")
    };
    assert_eq!(
        browser.select_observed_with_guard(&fruit.reference, "Green pear", &cancel, &exact, &apply),
        Err(DriverError::Denied)
    );
    browser
        .select_observed_with_guard(&fruit.reference, "Apple", &cancel, &exact, &apply)
        .unwrap();
    wait_for_text(&mut browser, "input/fruit/apple, change/fruit/apple");
    let radio = read(&mut browser, "First radio");
    browser
        .check_observed_with_guard(&radio.reference, true, &cancel, &allow, &apply)
        .unwrap();
    wait_for_text(&mut browser, "input/one/true, change/one/true");
    let peer = read(&mut browser, "Second radio");
    assert_eq!(
        browser.check_observed_with_guard(&peer.reference, true, &cancel, &allow, &apply),
        Err(DriverError::Unsupported)
    );
    assert!(!browser.snapshot().unwrap().text.contains("input/two/"));

    browser.navigate(&url("control-replace")).unwrap();
    let fruit = read(&mut browser, "Fruit choice");
    assert_eq!(
        browser.select_observed_with_guard(&fruit.reference, "Apple", &cancel, &exact, &apply),
        Err(DriverError::InteractionInterrupted)
    );
    let result = browser.snapshot().unwrap().text;
    assert!(
        result.contains("input/fruit/apple") && !result.contains("change/fruit/"),
        "{result}"
    );
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !request.contains("blocked-control"))
    );
    browser.close();
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn many_option_selects_stay_visible_list_every_choice_and_select_beyond_the_inline_limit() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let url = |path| format!("{}/{path}", fixture.origin);
    let open = |path| {
        Chromium::open_scoped_with_cancel(&executable, &url(path), &options, &cancel).unwrap()
    };
    let read = |browser: &mut Chromium, label| {
        browser
            .observe_semantics_with_cancel(&cancel)
            .unwrap()
            .elements
            .into_iter()
            .find(|element| element.label == label)
            .unwrap()
    };
    let allow = |_: ControlAccess<'_>| true;
    let apply = || true;

    let mut browser = open("many-options");
    let many = read(&mut browser, "Many choices");
    assert!(many.can_select);
    assert_eq!(many.options_total, Some(150));
    assert_eq!(many.options.len(), 100);
    assert_eq!(many.options[0].value, "v1", "disabled choices are not actionable");
    assert_eq!(many.selected_value.as_deref(), Some("v149"));
    let list = browser
        .read_options_with_cancel(&many.reference, &cancel)
        .unwrap();
    assert_eq!((list.total, list.items.len(), list.source_limited), (150, 150, false));
    assert!(list.items[0].disabled && !list.items[0].selected);
    assert_eq!(list.items[0].label, "候補0");
    assert!(list.items[149].selected && list.items[149].value == "v149");
    assert_eq!(list.items.iter().filter(|item| item.selected).count(), 1);
    // A choice beyond the inline page is still validated against the live DOM and selected.
    browser
        .select_observed_with_guard(&many.reference, "候補120", &cancel, &allow, &apply)
        .unwrap();
    wait_for_text(&mut browser, "change/many/v120");
    let many = read(&mut browser, "Many choices");
    assert_eq!(many.selected_value.as_deref(), Some("v120"));
    assert_eq!(
        browser.select_observed_with_guard(&many.reference, "候補0", &cancel, &allow, &apply),
        Err(DriverError::InvalidInput),
        "a disabled choice cannot be selected"
    );
    assert_eq!(
        browser.select_observed_with_guard(&many.reference, "nothing", &cancel, &allow, &apply),
        Err(DriverError::InvalidInput)
    );

    let big = read(&mut browser, "Big choices");
    assert_eq!(big.options_total, Some(600));
    let list = browser
        .read_options_with_cancel(&big.reference, &cancel)
        .unwrap();
    assert_eq!((list.total, list.items.len()), (600, 600));
    assert_eq!(list.items[599].value, "b599");
    assert_eq!(
        browser.select_observed_with_guard(&big.reference, "big599", &cancel, &allow, &apply),
        Err(DriverError::InvalidInput),
        "choices beyond the stored actionable limit fail closed"
    );
    browser
        .select_observed_with_guard(&big.reference, "big300", &cancel, &allow, &apply)
        .unwrap();
    wait_for_text(&mut browser, "change/big/b300");

    let masked = read(&mut browser, "Masked choices");
    let list = browser
        .read_options_with_cancel(&masked.reference, &cancel)
        .unwrap();
    let shown: Vec<_> = list
        .items
        .iter()
        .map(|item| (item.label.as_str(), item.value.as_str(), item.disabled))
        .collect();
    assert_eq!(
        shown,
        [
            ("Blue", "Blue", false),
            ("[redacted]", "[redacted]", false),
            ("Grouped", "Grouped", true)
        ]
    );
    assert!(list.items[0].selected, "the first option of a single select is selected by default");
    assert!(!format!("{list:?}").contains("secret-value"));

    let multiple = read(&mut browser, "Many multiple");
    assert!(!multiple.can_select && multiple.options.is_empty());
    assert_eq!(multiple.options_total, Some(2));
    assert_eq!(multiple.selected_value.as_deref(), Some("Alpha"));
    let list = browser
        .read_options_with_cancel(&multiple.reference, &cancel)
        .unwrap();
    assert_eq!(list.items.iter().filter(|item| item.selected).count(), 2);
    assert!(matches!(
        browser.read_options_with_cancel("sem-unknown", &cancel),
        Err(DriverError::Stale)
    ));
    browser.close();

    // A page that replaces a choice between the observation and the selection fails closed.
    let mut swapped = open("many-options-swap");
    let many = read(&mut swapped, "Many choices");
    fixture.replace_link.store(true, Ordering::Release);
    wait_for_text(&mut swapped, "Option was replaced");
    assert_eq!(
        swapped.select_observed_with_guard(&many.reference, "候補130", &cancel, &allow, &apply),
        Err(DriverError::Stale)
    );
    assert!(swapped.snapshot().unwrap().text.contains("Ready"));
    assert!(!swapped.snapshot().unwrap().text.contains("change/many"));
    // The list is read afresh from the same document, so it shows what is there now.
    let list = swapped
        .read_options_with_cancel(&many.reference, &cancel)
        .unwrap();
    assert_eq!(list.items[130].value, "v130");
    swapped.close();
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn browser_capture_redacts_pixels_restores_scripts_and_pins_viewport() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let url = |path| format!("{}/{path}", fixture.origin);
    let private_text = |text: &str| text.contains("fixture@example.test");
    let mut browser =
        Chromium::open_scoped_with_cancel(&executable, &url("capture"), &options, &cancel).unwrap();
    wait_for_text(&mut browser, "Ready to capture");

    let checks = AtomicUsize::new(0);
    assert!(matches!(
        browser.capture_masked_with_guard(&private_text, &cancel, &|| checks
            .fetch_add(1, Ordering::AcqRel)
            == 0),
        Err(DriverError::Cancelled)
    ));
    assert_eq!(checks.load(Ordering::Acquire), 2);
    let capture = browser
        .capture_masked_with_guard(&private_text, &cancel, &|| true)
        .unwrap();
    assert_eq!((capture.scroll_x, capture.scroll_y), (0., 100.));
    assert!(capture.width >= 580 && capture.height >= 210);
    assert!(capture.mask_count >= 5);
    assert_capture_pixel(&capture, 30, 28, true);
    for (x, y) in [(177, 55), (265, 93), (374, 138), (530, 180), (174, 205)] {
        assert_capture_pixel(&capture, x, y, false);
    }
    let configured = browser
        .capture_masked_selectors_with_guard(
            &["body > #public".to_owned()],
            &private_text,
            &cancel,
            &|| true,
        )
        .unwrap();
    assert_capture_pixel(&configured, 30, 28, false);
    assert_eq!(configured.mask_count, capture.mask_count + 1);
    assert!(matches!(
        browser.capture_masked_selectors_with_guard(
            &["#public:hover".to_owned()],
            &private_text,
            &cancel,
            &|| true,
        ),
        Err(DriverError::Denied)
    ));
    assert!(
        browser
            .capture_masked_selectors_with_guard(
                &["div >".to_owned()],
                &private_text,
                &cancel,
                &|| true,
            )
            .is_err()
    );
    fixture.replace_link.store(true, Ordering::Release);
    wait_for_text(&mut browser, "Script resumed");

    browser.navigate(&url("capture-shadow")).unwrap();
    assert!(matches!(
        browser.capture_masked_with_guard(&private_text, &cancel, &|| true),
        Err(DriverError::Denied)
    ));
    wait_for_text(&mut browser, "Usable after refusing capture");

    browser.navigate(&url("capture-split")).unwrap();
    let split = browser
        .capture_masked_with_guard(&private_text, &cancel, &|| true)
        .unwrap();
    assert_eq!(split.mask_count, 1);
    assert_capture_pixel(&split, 30, 28, false);
    browser.close();

    let mut static_browser = Chromium::open_scoped_with_cancel(
        &executable,
        &url("capture"),
        &BrowserOptions {
            javascript: false,
            ..options
        },
        &cancel,
    )
    .unwrap();
    wait_for_text(&mut static_browser, "Before script");
    let static_png = static_browser
        .capture_masked_with_guard(&private_text, &cancel, &|| true)
        .unwrap();
    assert_eq!((static_png.scroll_x, static_png.scroll_y), (0., 0.));
    assert_capture_pixel(&static_png, 30, 28, true);
    assert_capture_pixel(&static_png, 177, 155, false);
    let text = static_browser.snapshot().unwrap().text;
    assert!(
        text.contains("Before script") && !text.contains("Script resumed"),
        "{text}"
    );
    static_browser.close();
}

fn assert_capture_pixel(capture: &BrowserCapture, x: u32, y: u32, public_green: bool) {
    use adl_visual_codec::{Region, Transform, transform_png};
    let one_pixel = |bytes: &[u8], width, height, x, y| {
        transform_png(
            bytes,
            width,
            height,
            Transform::View {
                region: Region {
                    x,
                    y,
                    width: 1,
                    height: 1,
                },
                width: 1,
                height: 1,
            },
        )
        .unwrap()
    };
    // PNG references contain one opaque sRGB pixel in the codec's corresponding color type.
    let expected = match (public_green, capture.png[25]) {
        (false, 2) => {
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC"
        }
        (false, 6) => {
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYGD4DwABBAEAX+XDSwAAAABJRU5ErkJggg=="
        }
        (true, 2) => {
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgOMMAAAGcAM3f+RljAAAAAElFTkSuQmCC"
        }
        (true, 6) => {
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgOMPwHwADaAHM+4L44gAAAABJRU5ErkJggg=="
        }
        (_, color) => panic!("unexpected PNG color type {color}"),
    };
    let expected = base64::engine::general_purpose::STANDARD
        .decode(expected)
        .unwrap();
    assert_eq!(
        one_pixel(&capture.png, capture.width, capture.height, x, y),
        one_pixel(&expected, 1, 1, 0, 0),
        "pixel ({x},{y})"
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn trusted_click_delivers_once_and_never_retargets() {
    let fixture = Fixture::open();
    let executable = std::env::var_os("ADL_TEST_CHROMIUM")
        .map(PathBuf::from)
        .unwrap();
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let cancel = AtomicBool::new(false);
    let url = |path| format!("{}/{path}", fixture.origin);
    let mut browser = Chromium::open_scoped_with_trusted_click(
        &executable,
        &url("click-normal"),
        &options,
        false,
        &cancel,
    )
    .expect("open the trusted click fixture");
    let target = |browser: &mut Chromium| {
        browser
            .observe_semantics_with_cancel(&cancel)
            .unwrap()
            .elements
            .into_iter()
            .find(|candidate| candidate.label == "Click target")
            .unwrap()
            .reference
    };
    let first = target(&mut browser);
    assert_eq!(
        browser.click_observed_with_guard(&first, &cancel, &|| false),
        Err(DriverError::Cancelled)
    );
    assert!(browser.snapshot().unwrap().text.contains("Ready"));
    browser
        .click_observed_with_guard(&first, &cancel, &|| true)
        .unwrap();
    wait_for_text(
        &mut browser,
        "Clicks=1; down=true; up=true; trusted=true; leaf=inside",
    );
    wait_for_text(&mut browser, "Clipboard denied/denied");

    browser.navigate(&url("click-replace")).unwrap();
    let replaced = target(&mut browser);
    assert_eq!(
        browser.click_observed_with_guard(&replaced, &cancel, &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    let state = browser.snapshot().unwrap().text;
    assert!(state.contains("Original press=true"), "{state}");
    assert!(!state.contains("Clicks="), "{state}");
    assert_eq!(
        browser.click_observed_with_guard(&replaced, &cancel, &|| true),
        Err(DriverError::Stale)
    );

    browser.navigate(&url("click-overlay")).unwrap();
    let underlay = target(&mut browser);
    assert_eq!(
        browser.click_observed_with_guard(&underlay, &cancel, &|| true),
        Err(DriverError::Stale)
    );
    assert!(browser.snapshot().unwrap().text.contains("Ready"));

    browser.navigate(&url("click-normal")).unwrap();
    let before_cancel = target(&mut browser);
    let checks = AtomicUsize::new(0);
    assert_eq!(
        browser.click_observed_with_guard(&before_cancel, &cancel, &|| checks
            .fetch_add(1, Ordering::AcqRel)
            < 2),
        Err(DriverError::InteractionInterrupted)
    );
    let state = browser.snapshot().unwrap().text;
    assert!(state.contains("Original press=true"), "{state}");
    assert!(!state.contains("Clicks="), "{state}");
    let after_cancel = target(&mut browser);
    browser
        .click_observed_with_guard(&after_cancel, &cancel, &|| true)
        .unwrap();
    wait_for_text(
        &mut browser,
        "Clicks=1; down=true; up=true; trusted=true; leaf=inside",
    );
    browser.close();

    let mut synthetic =
        Chromium::open_scoped_with_cancel(&executable, &url("click-normal"), &options, &cancel)
            .unwrap();
    let original = target(&mut synthetic);
    synthetic
        .click_observed_with_guard(&original, &cancel, &|| true)
        .unwrap();
    wait_for_text(
        &mut synthetic,
        "Clicks=1; down=false; up=false; trusted=false; leaf=button",
    );
    assert!(
        !fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("blocked-click"))
    );
    assert!(matches!(
        Chromium::open_scoped_with_trusted_click(
            &executable,
            &url("click-normal").replace("127.0.0.1", "localhost"),
            &options,
            false,
            &cancel,
        ),
        Err(DriverError::Denied)
    ));
}
