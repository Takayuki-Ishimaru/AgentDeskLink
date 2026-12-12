//! Hover and keys of a guarded launch (`BrowserLaunch::guarded_input`): the proofs of the loopback
//! trusted-input launch on an ordinary session, and a document that reopens itself.

use std::sync::atomic::AtomicBool;

use adl_chromium_driver::{
    BrowserLaunch, BrowserLaunchMode, BrowserOptions, Chromium, ControlAccess, DriverError,
    PressKey, SemanticElement,
};

use super::{Fixture, wait_for_text};

pub(super) const FRAME: &str = r#"<!doctype html><title>Side frame</title><p>Side frame</p>"#;

/// `/guarded-plain`: a document that writes while it is parsed. `/guarded-reopen`: it replaces
/// itself after loading. `/guarded-open-on-key`: it tries to reopen itself during a key press.
/// `/guarded-borrowed`, `/guarded-borrowed-inert`: it tries that with the methods of a frame it
/// has just created (the second one a frame without script).
/// `/guarded-steal`, `/guarded-steal-foreign`: during a key press it reopens a frame, listens there
/// ahead of everything it can and moves the focus into it.
pub(super) const PAGE: &str = r#"<!doctype html><title>Guarded input fixture</title>
<link rel="icon" href="data:,">
<script>document.write('<p id="parsed">Parsed write kept</p>');</script>
<input id="edit" aria-label="Title editor" value="abcdef" style="position:absolute;left:20px;top:60px;width:140px">
<button id="menu" type="button" style="position:absolute;left:20px;top:110px;width:140px;height:40px">Display menu</button>
<p id="keys" style="position:absolute;top:150px">Waiting for keys</p><p id="log" style="position:absolute;top:180px">log:</p>
<iframe id="side" src="/guarded-frame" style="position:absolute;top:240px;width:300px;height:60px"></iframe>
<script>
  const path = location.pathname;
  const log = text => { document.querySelector('#log').textContent += ' ' + text; };
  const steal = () => {
    const side = document.querySelector('#side'), inner = side.contentDocument;
    if (path === '/guarded-steal-foreign') Document.prototype.open.call(inner); else inner.open();
    for (const type of ['keydown', 'keypress', 'keyup']) {
      side.contentWindow.addEventListener(type, event => {
        log('stolen-' + type + '-' + event.isTrusted);
        event.stopImmediatePropagation();
      }, true);
    }
    inner.write('<input id="steal">');
    inner.close();
    inner.getElementById('steal').focus();
    log('focus-moved');
  };
  const wire = () => {
    const edit = document.querySelector('#edit'), keys = document.querySelector('#keys'), events = [];
    edit.focus();
    for (const type of ['keydown', 'keypress', 'keyup']) {
      edit.addEventListener(type, event => {
        events.push(type + '/' + event.key + '/' + event.isTrusted);
        keys.textContent = events.join(', ');
        if (type !== 'keydown') return;
        if (path === '/guarded-open-on-key') {
          for (const call of [() => document.open(), () => document.write('<p>late</p>'), () => document.writeln('late')]) {
            try { call(); log('reopened'); } catch (error) { log('refused-' + error.name); }
          }
        }
        if (path.startsWith('/guarded-borrowed')) {
          // The same calls, taken from a document the page has just made.
          const frame = document.createElement('iframe');
          if (path === '/guarded-borrowed-inert') frame.setAttribute('sandbox', 'allow-same-origin');
          document.body.append(frame);
          const other = frame.contentWindow.Document.prototype;
          for (const call of [() => other.open.call(document), () => other.write.call(document, '<p>late</p>')]) {
            try { call(); log('reopened'); } catch (error) { log('refused-' + error.name); }
          }
        }
        if (path.startsWith('/guarded-steal')) steal();
      });
    }
    document.querySelector('#menu').addEventListener('pointerover', event => log('hover-' + event.isTrusted));
  };
  if (path === '/guarded-reopen') {
    addEventListener('load', () => setTimeout(() => {
      document.open();
      // Added right after the reopening: it must still come after the guard.
      addEventListener('pointerover', event => {
        if (event.isTrusted && event.target.id !== 'menu') document.title = 'Unjudged pointer';
      }, true);
      document.write('<!doctype html><title>Reopened</title>' +
        '<script>addEventListener("keydown", event => { if (event.target.id !== "edit") document.title = "Unjudged key"; }, true);<\/script>' +
        '<input id="edit" aria-label="Title editor" value="abcdef" style="position:absolute;left:20px;top:60px;width:140px">' +
        '<button id="menu" type="button" style="position:absolute;left:20px;top:110px;width:140px;height:40px">Display menu</button>' +
        '<p id="keys" style="position:absolute;top:150px">Reopened keys</p><p id="log" style="position:absolute;top:180px">log:</p>');
      document.close();
      wire();
    }, 0));
  } else {
    wire();
  }
</script>"#;

fn options(fixture: &Fixture) -> BrowserOptions {
    BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    }
}

fn guarded() -> BrowserLaunch {
    BrowserLaunch { guarded_input: true, ..BrowserLaunch::default() }
}

fn open(fixture: &Fixture, page: &str, cancel: &AtomicBool) -> Chromium {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let url = format!("{}/{page}", fixture.origin);
    Chromium::open_scoped_with_launch(&executable, &url, &options(fixture), guarded(), cancel).unwrap()
}

fn find(browser: &mut Chromium, cancel: &AtomicBool, label: &str) -> SemanticElement {
    browser
        .observe_semantics_with_cancel(cancel)
        .unwrap()
        .elements
        .into_iter()
        .find(|element| element.label == label)
        .unwrap()
}

fn allow(_: ControlAccess<'_>) -> bool {
    true
}

fn text(browser: &mut Chromium) -> String {
    browser.snapshot().unwrap().text
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn guarded_launch_hovers_and_presses_with_every_proof_and_keeps_dom_clicks() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&fixture, "input-normal", &cancel);

    // Hover: denied, cancelled, then exactly one trusted move at the proved element; no click.
    let menu = find(&mut browser, &cancel, "Display menu");
    assert_eq!(
        browser.hover_observed_with_guard(&menu.reference, &cancel, &|_| false, &|| true),
        Err(DriverError::Denied)
    );
    assert_eq!(
        browser.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| false),
        Err(DriverError::Cancelled)
    );
    wait_for_text(&mut browser, "Waiting for pointer");
    browser.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true).unwrap();
    wait_for_text(&mut browser, "Hovered original=true leaf=inside");
    assert!(!text(&mut browser).contains("Unexpected click"));
    // The revision ended with the hover.
    assert_eq!(
        browser.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true),
        Err(DriverError::Stale)
    );

    // Keys: only at the focused, proved control; the page's reads and writes stay closed.
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(&editor.reference, PressKey::ArrowLeft, &cancel, &allow, &|| true)
        .unwrap();
    let seen = text(&mut browser);
    assert!(
        seen.contains("keydown/ArrowLeft/true/caret=3/repeat=false, keyup/ArrowLeft/true/caret=2/repeat=false"),
        "{seen}"
    );
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(&editor.reference, PressKey::Escape, &cancel, &allow, &|| true)
        .unwrap();
    assert!(text(&mut browser).contains("keyup/Escape/true"));
    let editor = find(&mut browser, &cancel, "Title editor");
    assert_eq!(
        browser.press_observed_with_guard(&editor.reference, PressKey::Home, &cancel, &|_| false, &|| true),
        Err(DriverError::Denied)
    );

    // A click of this launch is still a DOM click: the page sees an untrusted event.
    let other = find(&mut browser, &cancel, "Other menu");
    browser.click_observed_with_guard(&other.reference, &cancel, &|| true).unwrap();
    wait_for_text(&mut browser, "Unexpected click");

    // The page that moves the focus during the press interrupts it; the key never reaches the
    // protected field.
    browser.navigate(&format!("{}/input-focus-change", fixture.origin)).unwrap();
    let editor = find(&mut browser, &cancel, "Title editor");
    assert_eq!(
        browser.press_observed_with_guard(&editor.reference, PressKey::Home, &cancel, &allow, &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    let seen = text(&mut browser);
    assert!(
        seen.contains("keydown/Home/true") && !seen.contains("keyup/Home/")
            && !seen.contains("Unexpected protected key"),
        "{seen}"
    );

    // A control the page replaces under the pointer, a covered and an unfocused control.
    browser.navigate(&format!("{}/input-retarget-hover", fixture.origin)).unwrap();
    let replaced = find(&mut browser, &cancel, "Display menu");
    assert_eq!(
        browser.hover_observed_with_guard(&replaced.reference, &cancel, &allow, &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    assert!(!text(&mut browser).contains("Retargeted pointer"));
    for page in ["input-covered", "input-unfocused"] {
        browser.navigate(&format!("{}/{page}", fixture.origin)).unwrap();
        let editor = find(&mut browser, &cancel, "Title editor");
        assert_eq!(
            browser.press_observed_with_guard(&editor.reference, PressKey::End, &cancel, &allow, &|| true),
            Err(DriverError::Stale)
        );
        wait_for_text(&mut browser, "Waiting for keys");
    }
    assert!(
        fixture.requests.lock().unwrap().iter().all(|entry| !entry.contains("unapproved-input")),
        "{:?}",
        fixture.requests.lock().unwrap()
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn guarded_launch_needs_a_headless_scripted_session_that_is_not_handed_over() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let url = format!("{}/input-normal", fixture.origin);
    let visible = BrowserLaunch { mode: BrowserLaunchMode::Visible, ..guarded() };
    assert_eq!(
        Chromium::open_scoped_with_launch(&executable, &url, &options(&fixture), visible.clone(), &cancel).err(),
        Some(DriverError::Unsupported)
    );
    assert_eq!(
        Chromium::open_scoped_for_handoff(&executable, &url, &options(&fixture), visible, &cancel).err(),
        Some(DriverError::Unsupported)
    );
    let unscripted = BrowserOptions { javascript: false, ..options(&fixture) };
    assert_eq!(
        Chromium::open_scoped_with_launch(&executable, &url, &unscripted, guarded(), &cancel).err(),
        Some(DriverError::Unsupported)
    );
    assert!(fixture.requests.lock().unwrap().is_empty());
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn guarded_document_may_write_and_reopen_itself_but_never_loses_its_guard() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);

    // A write while the document is parsed is an ordinary write.
    let mut browser = open(&fixture, "guarded-plain", &cancel);
    wait_for_text(&mut browser, "Parsed write kept");
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(&editor.reference, PressKey::ArrowLeft, &cancel, &allow, &|| true)
        .unwrap();
    assert!(text(&mut browser).contains("keydown/ArrowLeft/true, keyup/ArrowLeft/true"));

    // A document that replaced itself is guarded again before any of its scripts ran: hover and
    // keys work, and listeners the page added first never saw an event the guard had not judged.
    browser.navigate(&format!("{}/guarded-reopen", fixture.origin)).unwrap();
    wait_for_text(&mut browser, "Reopened keys");
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(&editor.reference, PressKey::ArrowLeft, &cancel, &allow, &|| true)
        .unwrap();
    let menu = find(&mut browser, &cancel, "Display menu");
    browser.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true).unwrap();
    let seen = browser.snapshot().unwrap();
    assert!(
        seen.text.contains("keydown/ArrowLeft/true, keyup/ArrowLeft/true") && seen.text.contains("hover-true"),
        "{seen:?}"
    );
    assert!(!format!("{seen:?}").contains("Unjudged"), "{seen:?}");

    // While a key is armed the document cannot be reopened, by any of the three calls.
    browser.navigate(&format!("{}/guarded-open-on-key", fixture.origin)).unwrap();
    wait_for_text(&mut browser, "Waiting for keys");
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(&editor.reference, PressKey::ArrowLeft, &cancel, &allow, &|| true)
        .unwrap();
    let seen = text(&mut browser);
    assert!(
        seen.contains("log: refused-SecurityError refused-SecurityError refused-SecurityError")
            && !seen.contains("reopened")
            && seen.contains("keyup/ArrowLeft/true"),
        "{seen}"
    );

    // The methods of a document the page creates during the press are announced like its own.
    for page in ["guarded-borrowed", "guarded-borrowed-inert"] {
        browser.navigate(&format!("{}/{page}", fixture.origin)).unwrap();
        wait_for_text(&mut browser, "Waiting for keys");
        let editor = find(&mut browser, &cancel, "Title editor");
        let pressed = browser
            .press_observed_with_guard(&editor.reference, PressKey::ArrowLeft, &cancel, &allow, &|| true);
        let seen = text(&mut browser);
        assert_eq!(pressed, Ok(()), "{page}: {seen}");
        assert!(
            seen.contains("log: refused-SecurityError refused-SecurityError")
                && !seen.contains("reopened")
                && seen.contains("keyup/ArrowLeft/true"),
            "{page}: {seen}"
        );
    }

    // The page reopens another document of the page during the press, listens there first and
    // moves the focus into it: the press is interrupted and no key event is seen there.
    for page in ["guarded-steal", "guarded-steal-foreign"] {
        browser.navigate(&format!("{}/{page}", fixture.origin)).unwrap();
        wait_for_text(&mut browser, "Waiting for keys");
        let editor = find(&mut browser, &cancel, "Title editor");
        assert_eq!(
            browser.press_observed_with_guard(&editor.reference, PressKey::Enter, &cancel, &allow, &|| true),
            Err(DriverError::InteractionInterrupted),
            "{page}"
        );
        let seen = text(&mut browser);
        assert!(seen.contains("focus-moved") && !seen.contains("stolen-"), "{page}: {seen}");
    }
}
