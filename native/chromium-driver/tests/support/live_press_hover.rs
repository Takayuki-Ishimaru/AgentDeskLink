use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use adl_chromium_driver::{
    BrowserLaunch, BrowserOptions, Chromium, ControlAccess, DriverError, PressKey, SelectorAction,
    SelectorRule, SemanticElement,
};

use super::{Fixture, wait_for_text};

pub(super) const FIXTURE: &str = r#"<!doctype html><title>Trusted input fixture</title>
<link rel="icon" href="data:,"><style>
#menu {position:absolute;left:20px;top:25px;width:140px;height:44px}
#inside{display:block}
#edit {position:absolute;left:20px;top:100px;width:140px}
#guarded {position:absolute;left:210px;top:100px;width:140px}
#outside {position:absolute;left:210px;top:30px;width:140px}
#anchor {position:absolute;left:390px;top:30px;width:140px}
#anchor-leaf {display:block}
#link-shield {position:absolute;left:385px;top:25px;width:150px;height:36px;background:#eee;z-index:10}
#receipt {position:absolute;top:145px}
#keys {position:absolute;top:195px}
#shield {position:absolute;left:15px;top:95px;width:155px;height:45px;background:#eee;z-index:10}
</style>
<button id="menu" type="button" aria-label="Display menu"><span id="inside">Show menu</span></button>
<button id="outside" type="button">Other menu</button>
<a id="anchor" href="/hover-destination"><span id="anchor-leaf">Docs details</span></a>
<input id="edit" name="subject" aria-label="Title editor" value="abcdef">
<datalist id="choices"><option value="Choice one"></datalist>
<input id="guarded" type="password" aria-label="Protected field">
<p id="receipt">Waiting for pointer</p><p id="keys">Waiting for keys</p><p id="enter"></p>
<script>
  const menu = document.querySelector('#menu'), edit = document.querySelector('#edit');
  const guarded = document.querySelector('#guarded'), keys = document.querySelector('#keys');
  const receipt = document.querySelector('#receipt');
  const path = location.pathname;
  const anchor = document.querySelector('#anchor');
  if (path === '/input-key-options') edit.setAttribute('list', 'choices');
  if (path === '/input-link-overlay') {
    const shield = document.createElement('div');
    shield.id = 'link-shield';
    document.body.append(shield);
  }
  if (path !== '/input-unfocused') {
    edit.focus();
    edit.setSelectionRange(3,3);
  }
  if (path === '/input-covered') {
    const shield = document.createElement('div');
    shield.id='shield';
    document.body.append(shield);
  }
  document.addEventListener('pointerover', event => {
    if (event.target.closest('#menu') === menu) {
      receipt.textContent = 'Hovered original=' + event.isTrusted + ' leaf=' + event.target.id;
      fetch('/unapproved-input-hover').catch(() => {});
      if (path === '/input-retarget-hover') menu.replaceWith(menu.cloneNode(true));
    } else if (event.target.closest('#menu')) receipt.textContent = 'Retargeted pointer';
  });
  anchor.addEventListener('pointerover', event => {
    receipt.textContent = 'Anchor hover=' + event.isTrusted + ' leaf=' + event.target.id;
    fetch('/unapproved-input-link').catch(() => {});
    if (path === '/input-link-retarget') anchor.href = '/hover-other-destination';
  });
  anchor.addEventListener('mouseenter', event => {
    document.querySelector('#enter').textContent = 'Entered anchor=' + event.isTrusted;
  });
  document.addEventListener('pointermove', event => {
    if (event.target.closest('#menu') && event.target.closest('#menu') !== menu)
      receipt.textContent = 'Retargeted pointer';
  });
  menu.addEventListener('mouseenter', event => {
    document.querySelector('#enter').textContent = 'Entered menu=' + event.isTrusted;
  });
  document.addEventListener('click', () => receipt.textContent = 'Unexpected click');

  const events = [];
  const record = text => { events.push(text); keys.textContent = events.join(', '); };
  for (const type of ['keydown','keyup','keypress']) {
    guarded.addEventListener(type, () => record('Unexpected protected key'));
    edit.addEventListener(type, event => {
      record(type + '/' + event.key + '/' + event.isTrusted + '/caret=' + edit.selectionStart + '/repeat=' + event.repeat);
      if (type === 'keydown') {
        fetch('/unapproved-input-write',{method:'POST',body:'fixture'}).catch(() => {});
        if (path === '/input-focus-change') guarded.focus();
      }
    });
  }
</script>"#;

fn open(fixture: &Fixture, page: &str, trusted: bool, cancel: &AtomicBool) -> Chromium {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        resource_origins: Vec::new(),
        allow_loopback: true,
        javascript: true,
    };
    let url = format!("{}/{page}", fixture.origin);
    if trusted {
        Chromium::open_scoped_with_trusted_click(&executable, &url, &options, false, cancel)
            .unwrap()
    } else {
        Chromium::open_scoped_with_cancel(&executable, &url, &options, cancel).unwrap()
    }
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

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_link_hover_pins_the_destination_and_rejects_overlay_and_retargeting() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "input-normal", true, &cancel);
    let anchor = find(&mut browser, &cancel, "Docs details");
    assert!(anchor.can_hover);
    assert_eq!(
        browser.hover_observed_with_guard(&anchor.reference, &cancel, &allow, &|| true),
        Err(DriverError::Denied)
    );
    let allow_anchor = |proof: ControlAccess<'_>, target: Option<&url::Url>| {
        proof.label == "Docs details"
            && target.is_some_and(|url| url.path() == "/hover-destination")
    };
    assert_eq!(
        browser.hover_observed_with_policy_guard(
            &anchor.reference,
            &cancel,
            &|_, _| false,
            &|| true
        ),
        Err(DriverError::Denied)
    );
    browser
        .hover_observed_with_policy_guard(&anchor.reference, &cancel, &allow_anchor, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "Anchor hover=true leaf=anchor-leaf");
    wait_for_text(&mut browser, "Entered anchor=true");
    browser.close();

    for (path, error) in [
        ("input-link-overlay", DriverError::Stale),
        ("input-link-retarget", DriverError::InteractionInterrupted),
    ] {
        let mut browser = open(&site, path, true, &cancel);
        let anchor = find(&mut browser, &cancel, "Docs details");
        assert_eq!(
            browser.hover_observed_with_policy_guard(
                &anchor.reference,
                &cancel,
                &allow_anchor,
                &|| true
            ),
            Err(error)
        );
        let text = browser.snapshot().unwrap().text;
        if path == "input-link-overlay" {
            assert!(text.contains("Waiting for pointer"), "{text}");
        } else {
            assert!(
                text.contains("Anchor hover=true") && !text.contains("Entered anchor=true"),
                "{text}"
            );
        }
        assert!(!text.contains("Unexpected click"), "{text}");
    }
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("unapproved-input")
                && !entry.contains("/hover-destination"))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_extended_keys_preserve_trusted_down_up_and_reject_datalist() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "input-normal", true, &cancel);
    let keys = [
        PressKey::ArrowUp,
        PressKey::ArrowDown,
        PressKey::PageUp,
        PressKey::PageDown,
        PressKey::Escape,
    ];
    for key in keys {
        let editor = find(&mut browser, &cancel, "Title editor");
        browser
            .press_observed_with_guard(&editor.reference, key, &cancel, &allow, &|| true)
            .unwrap();
        wait_for_text(&mut browser, &format!("keydown/{}/true", key.name()));
        wait_for_text(&mut browser, &format!("keyup/{}/true", key.name()));
        assert_eq!(
            browser.press_observed_with_guard(&editor.reference, key, &cancel, &allow, &|| true),
            Err(DriverError::Stale)
        );
    }
    let text = browser.snapshot().unwrap().text;
    assert!(
        !text.contains("keypress/") && !text.contains("Unexpected protected key"),
        "{text}"
    );
    browser
        .navigate(&format!("{}/input-key-options", site.origin))
        .unwrap();
    for key in keys {
        let editor = find(&mut browser, &cancel, "Title editor");
        assert_eq!(
            browser.press_observed_with_guard(&editor.reference, key, &cancel, &allow, &|| true),
            Err(DriverError::Stale)
        );
    }
    wait_for_text(&mut browser, "Waiting for keys");
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("unapproved-input"))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_selector_hover_and_press_deliver_only_authorized_trusted_input() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let mut browser = Chromium::open_scoped_with_launch(
        &executable,
        &format!("{}/input-normal", site.origin),
        &BrowserOptions {
            allowed_origins: vec![site.origin.clone()],
            javascript: true,
            allow_loopback: true,
            ..BrowserOptions::default()
        },
        BrowserLaunch {
            compatibility_input: true,
            ..BrowserLaunch::default()
        },
        &cancel,
    )
    .unwrap();
    browser
        .restrict_selector_controls(vec![
            SelectorRule {
                selector: "#menu".into(),
                actions: vec![SelectorAction::Hover],
            },
            SelectorRule {
                selector: "#edit".into(),
                actions: vec![SelectorAction::Press],
            },
        ])
        .unwrap();
    let outside = find(&mut browser, &cancel, "Other menu");
    assert_eq!(
        browser.hover_observed_with_guard(&outside.reference, &cancel, &allow, &|| true),
        Err(DriverError::SelectorDenied)
    );
    wait_for_text(&mut browser, "Waiting for pointer");
    let menu = find(&mut browser, &cancel, "Display menu");
    browser
        .hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "Hovered original=true leaf=inside");
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(&editor.reference, PressKey::Home, &cancel, &allow, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "keyup/Home/true/caret=0/repeat=false");
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("unapproved-input"))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_hover_only_moves_exact_authorized_pointer() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&fixture, "input-normal", true, &cancel);
    let menu = find(&mut browser, &cancel, "Display menu");
    assert!(menu.can_hover);
    assert_eq!(
        browser.hover_observed_with_guard(&menu.reference, &cancel, &|_| false, &|| true),
        Err(DriverError::Denied)
    );
    assert_eq!(
        browser.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| false),
        Err(DriverError::Cancelled)
    );
    wait_for_text(&mut browser, "Waiting for pointer");
    browser
        .hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "Hovered original=true leaf=inside");
    wait_for_text(&mut browser, "Entered menu=true");
    assert!(
        !browser
            .snapshot()
            .unwrap()
            .text
            .contains("Unexpected click")
    );
    assert_eq!(
        browser.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true),
        Err(DriverError::Stale)
    );

    browser.close();
    let mut browser = open(&fixture, "input-retarget-hover", true, &cancel);
    let replaced = find(&mut browser, &cancel, "Display menu");
    assert_eq!(
        browser.hover_observed_with_guard(&replaced.reference, &cancel, &allow, &|| true),
        Err(DriverError::InteractionInterrupted)
    );
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains("Hovered original=true")
            && !text.contains("Retargeted pointer")
            && !text.contains("Unexpected click"),
        "{text}"
    );
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("unapproved-input"))
    );

    let mut untrusted = open(&fixture, "input-normal", false, &cancel);
    let menu = find(&mut untrusted, &cancel, "Display menu");
    assert!(menu.can_hover);
    assert_eq!(
        untrusted.hover_observed_with_guard(&menu.reference, &cancel, &allow, &|| true),
        Err(DriverError::Unsupported)
    );
    let editor = find(&mut untrusted, &cancel, "Title editor");
    assert!(editor.can_press);
    assert_eq!(
        untrusted.press_observed_with_guard(
            &editor.reference,
            PressKey::Home,
            &cancel,
            &allow,
            &|| true
        ),
        Err(DriverError::Unsupported)
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_press_only_delivers_navigation_keys_and_cleans_up() {
    let fixture = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&fixture, "input-normal", true, &cancel);
    let editor = find(&mut browser, &cancel, "Title editor");
    assert!(editor.can_press);
    assert!(PressKey::parse("Shift+Enter").is_none());
    assert!(PressKey::parse("Shift+Space").is_none());
    assert_eq!(
        browser.press_observed_with_guard(
            &editor.reference,
            PressKey::ArrowLeft,
            &cancel,
            &|_| false,
            &|| true
        ),
        Err(DriverError::Denied)
    );
    assert_eq!(
        browser.press_observed_with_guard(
            &editor.reference,
            PressKey::ArrowLeft,
            &cancel,
            &allow,
            &|| false
        ),
        Err(DriverError::Cancelled)
    );
    wait_for_text(&mut browser, "Waiting for keys");
    browser
        .press_observed_with_guard(
            &editor.reference,
            PressKey::ArrowLeft,
            &cancel,
            &allow,
            &|| true,
        )
        .unwrap();
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains(
            "keydown/ArrowLeft/true/caret=3/repeat=false, keyup/ArrowLeft/true/caret=2/repeat=false"
        ),
        "{text}"
    );
    assert!(
        !text.contains("keypress") && !text.contains("Unexpected protected key"),
        "{text}"
    );

    let editor = find(&mut browser, &cancel, "Title editor");
    let checks = AtomicUsize::new(0);
    assert_eq!(
        browser.press_observed_with_guard(
            &editor.reference,
            PressKey::ArrowRight,
            &cancel,
            &allow,
            &|| checks.fetch_add(1, Ordering::AcqRel) == 0
        ),
        Err(DriverError::InteractionInterrupted)
    );
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains("keydown/ArrowRight/true") && !text.contains("keyup/ArrowRight/"),
        "{text}"
    );
    let editor = find(&mut browser, &cancel, "Title editor");
    browser
        .press_observed_with_guard(
            &editor.reference,
            PressKey::ArrowRight,
            &cancel,
            &allow,
            &|| true,
        )
        .unwrap();
    let text = browser.snapshot().unwrap().text;
    assert!(text.contains("keydown/ArrowRight/true/caret=3/repeat=false, keyup/ArrowRight/true/caret=4/repeat=false"),"{text}");

    browser
        .navigate(&format!("{}/input-focus-change", fixture.origin))
        .unwrap();
    let editor = find(&mut browser, &cancel, "Title editor");
    assert_eq!(
        browser.press_observed_with_guard(
            &editor.reference,
            PressKey::Home,
            &cancel,
            &allow,
            &|| true
        ),
        Err(DriverError::InteractionInterrupted)
    );
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains("keydown/Home/true")
            && !text.contains("keyup/Home/")
            && !text.contains("Unexpected protected key"),
        "{text}"
    );

    for page in ["input-covered", "input-unfocused"] {
        browser
            .navigate(&format!("{}/{page}", fixture.origin))
            .unwrap();
        let editor = find(&mut browser, &cancel, "Title editor");
        assert_eq!(
            browser.press_observed_with_guard(
                &editor.reference,
                PressKey::End,
                &cancel,
                &allow,
                &|| true
            ),
            Err(DriverError::Stale)
        );
        wait_for_text(&mut browser, "Waiting for keys");
    }
    assert!(
        fixture
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("unapproved-input"))
    );
}
