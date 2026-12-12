use std::sync::atomic::AtomicBool;

use adl_chromium_driver::{BrowserOptions, Chromium, ControlAccess, DriverError, PressKey};

use super::{Fixture, wait_for_text};

pub(super) const PAGE: &str = r#"<!doctype html><title>Guarded browser keys</title>
<link rel="icon" href="data:,">
<style>input,textarea,button{display:block;width:180px;margin:12px 0}</style>
<main id="fixture"></main><p id="receipt">Waiting for input</p>
<script>
const path=location.pathname.slice('/key-fixture-'.length);
const markup={
    text:'<textarea id="start" aria-label="Draft editor">ab</textarea>',
    button:'<button type="button" id="start">Preview panel</button>',
    cancelled:'<button type="button" id="start">Preview panel</button>',
    'cancelled-release':'<button type="button" id="start">Preview panel</button>',
    form:'<form method="post" action="/unapproved-key-write"><input id="start" name="draft" aria-label="Draft editor"><button>Submit form</button></form>',
    tab:'<input id="start" aria-label="First editor"><input id="next" aria-label="Next editor">',
    'tab-cancel':'<input id="start" aria-label="First editor"><input id="next" aria-label="Next editor">',
    'tab-scripted':'<input id="start" aria-label="First editor"><input id="next" aria-label="Next editor">',
    'tab-retarget':'<input id="start" aria-label="First editor"><input id="next" aria-label="Next editor"><input id="protected" type="password">',
    'tab-private':'<input id="start" aria-label="First editor"><input id="protected" type="password"><input id="next" aria-label="Next editor">',
    'tab-order':'<input id="start" aria-label="First editor"><input id="next" aria-label="Next editor" tabindex="1">',
    'tab-indexed':'<input id="zero" aria-label="Zero editor"><input id="three" tabindex="3" aria-label="Third editor"><input id="start" tabindex="1" aria-label="First editor"><input id="skip" tabindex="-1" aria-label="Skipped editor"><a id="two" tabindex="2" href="/key-link-destination">Second link</a><input id="tie" tabindex="2" aria-label="Tie editor"><input id="flag" type="checkbox" tabindex="4" aria-label="Demo flag"><select id="choice" tabindex="5" aria-label="Demo choice"><option>First choice</option></select>',
    'tab-index-change':'<input id="start" tabindex="1" aria-label="First editor"><input id="next" tabindex="2" aria-label="Next editor"><input id="other" tabindex="3" aria-label="Other editor">',
    'tab-negative':'<input id="start" tabindex="-1" aria-label="First editor"><input id="next" aria-label="Next editor">',
    'tab-radio-groups':'<input id="start" tabindex="1" aria-label="First editor"><form id="first"><input type="radio" name="choice" id="unchecked" aria-label="Unchecked option"><input id="between" aria-label="Middle editor"><input type="radio" name="choice" id="selected" aria-label="Selected option" checked></form><form id="second"><input type="radio" name="choice" id="disabled" aria-label="Disabled option" disabled><input type="radio" name="choice" id="first-option" aria-label="First option"><input type="radio" name="choice" id="second-choice" aria-label="Second option"></form><input id="next" aria-label="Next editor">',
    'tab-radio-change':'<input id="start" aria-label="First editor"><input type="radio" name="choice" id="selected" aria-label="Selected option" checked><input type="radio" name="choice" id="unchecked" aria-label="Unchecked option">',
    'tab-shadow':'<input id="start" aria-label="First editor"><div id="shadow"></div><input id="next" aria-label="Next editor">'
};
fixture.innerHTML=path.startsWith('link') ? '<a id="start" href="/key-link-destination">Read report</a>' : markup[path];
const started=document.getElementById('start');
if(path==='tab-shadow') document.getElementById('shadow').attachShadow({mode:'closed'}).innerHTML='<input>';
started.focus();
if(path==='text') started.setSelectionRange(1,1);
const events=[];
const add=text=>{events.push(text);receipt.textContent=events.join('; ');};
const keyName=event=>event.key===' '?'literal-space':event.key;
for(const type of ['keydown','keypress','keyup']) {
    document.addEventListener(type,event=>{
        add(event.type+'/'+keyName(event)+'/'+event.target.id+'/'+event.isTrusted);
        if(type==='keydown' && ['cancelled','tab-cancel','tab-scripted','tab-retarget'].includes(path)) event.preventDefault();
        if(type==='keyup' && path==='cancelled-release') event.preventDefault();
        if(type==='keydown' && path==='tab-scripted') document.getElementById('next').focus();
        if(type==='keydown' && path==='tab-retarget') document.getElementById('protected').focus();
        if(type==='keydown' && path==='tab-index-change') document.getElementById('next').tabIndex = 4;
        if(type==='keydown' && path==='tab-radio-change') document.getElementById('unchecked').checked = true;
        if(type==='keydown' && path==='link-key-cancelled') event.preventDefault();
        if(type==='keydown' && path==='link-key-nested') {
            started.dispatchEvent(new MouseEvent('click',{bubbles:true,cancelable:true,composed:true}));
        }
    });
}
document.addEventListener('input',event=>add('edit/'+event.inputType+'/'+event.target.id+'/'+event.isTrusted));
document.addEventListener('click',event=>{
    add('click/'+event.target.id+'/'+event.isTrusted+'/'+event.detail);
    fetch('/unapproved-key-write',{method:'POST',body:'fixture'}).catch(()=>{});
    if (!path.startsWith('link') || !event.isTrusted) return;
    if (path==='link-cancelled' || path==='link-nested' || path==='link-scripted') event.preventDefault();
    if (path==='link-nested') started.dispatchEvent(new MouseEvent('click',{bubbles:true,cancelable:true,composed:true}));
    if (path==='link-scripted') location.href = started.href;
    if (path==='link-stopped-propagation') event.stopPropagation();
    sessionStorage.setItem('keyboard-click-receipt', receipt.textContent);
});
document.addEventListener('focusin',event=>add('focus/'+event.target.id));
</script>"#;

pub(super) const LINK_DESTINATION: &str = r#"<!doctype html><title>Keyboard link destination</title>
<link rel="icon" href="data:,"><p id="receipt">Destination reached</p>
<script>receipt.textContent += ' ' + sessionStorage.getItem('keyboard-click-receipt');</script>"#;

fn open(site: &Fixture, page: &str, cancel: &AtomicBool) -> Chromium {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let options = BrowserOptions {
        allowed_origins: vec![site.origin.clone()],
        allow_loopback: true,
        javascript: true,
        ..BrowserOptions::default()
    };
    Chromium::open_scoped_with_trusted_click(
        &executable,
        &format!("{}/key-fixture-{page}", site.origin),
        &options,
        false,
        cancel,
    )
    .unwrap_or_else(|error| panic!("open {page}: {error:?}"))
}

fn reference(browser: &mut Chromium, label: &str, cancel: &AtomicBool) -> String {
    browser
        .observe_semantics_with_cancel(cancel)
        .unwrap()
        .elements
        .into_iter()
        .find(|element| element.label == label)
        .unwrap()
        .reference
}

fn allow(_: ControlAccess<'_>) -> bool {
    true
}

fn press(
    browser: &mut Chromium,
    label: &str,
    key: &str,
    cancel: &AtomicBool,
) -> Result<(), DriverError> {
    let source = reference(browser, label, cancel);
    browser.press_observed_with_guard(
        &source,
        PressKey::parse(key).unwrap(),
        cancel,
        &allow,
        &|| true,
    )
}

fn no_writes(site: &Fixture) {
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !request.contains("/unapproved-key-write"))
    );
}

fn no_key_effects(text: &str) {
    assert!(
        ["keydown/", "keypress/", "keyup/", "click/", "edit/"]
            .iter()
            .all(|marker| !text.contains(marker)),
        "{text}"
    );
}

fn press_with_link(
    browser: &mut Chromium,
    label: &str,
    key: PressKey,
    cancel: &AtomicBool,
) -> Result<(), DriverError> {
    let source = reference(browser, label, cancel);
    browser.press_observed_with_policy_guard(
        &source,
        key,
        cancel,
        &|_, destination| destination.is_none_or(|url| url.path() == "/key-link-destination"),
        &|| true,
    )
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_enter_link_requires_an_exact_trusted_default_navigation() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "link", &cancel);
    let source = reference(&mut browser, "Read report", &cancel);
    assert_eq!(
        browser.press_observed_with_policy_guard(
            &source,
            PressKey::Enter,
            &cancel,
            &|_, _| false,
            &|| true,
        ),
        Err(DriverError::Denied)
    );
    no_key_effects(&browser.snapshot().unwrap().text);
    press_with_link(&mut browser, "Read report", PressKey::Enter, &cancel).unwrap();
    wait_for_text(&mut browser, "click/start/true/0");
    assert!(
        browser
            .snapshot()
            .unwrap()
            .url
            .ends_with("/key-link-destination")
    );
    browser.back_with_guard(&cancel, &|| true).unwrap();
    assert!(
        browser
            .snapshot()
            .unwrap()
            .url
            .ends_with("/key-fixture-link")
    );
    for page in ["link-cancelled", "link-key-cancelled"] {
        browser
            .navigate(&format!("{}/key-fixture-{page}", site.origin))
            .unwrap();
        press_with_link(&mut browser, "Read report", PressKey::Enter, &cancel).unwrap();
        let snap = browser.snapshot().unwrap();
        assert!(snap.url.ends_with(page), "{}", snap.url);
        assert_eq!(
            snap.text.contains("click/start/true/0"),
            page == "link-cancelled",
            "{}",
            snap.text
        );
    }
    browser.close();
    for page in [
        "link-nested",
        "link-key-nested",
        "link-scripted",
        "link-stopped-propagation",
    ] {
        let mut browser = open(&site, page, &cancel);
        assert_eq!(
            press_with_link(&mut browser, "Read report", PressKey::Enter, &cancel),
            Err(DriverError::InteractionUncertain),
            "{page}",
        );
    }
    assert_eq!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("GET /key-link-destination "))
            .count(),
        1
    );
    no_writes(&site);
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_follows_positive_ties_and_zero_without_unapproved_focus_notifications() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "tab-indexed", &cancel);
    let source = reference(&mut browser, "First editor", &cancel);
    assert_eq!(
        browser.press_observed_with_policy_guard(
            &source,
            PressKey::Tab,
            &cancel,
            &|_, url| url.is_none(),
            &|| true,
        ),
        Err(DriverError::Denied)
    );
    no_key_effects(&browser.snapshot().unwrap().text);
    for (origin, target) in [
        ("First editor", "two"),
        ("Second link", "tie"),
        ("Tie editor", "three"),
        ("Third editor", "flag"),
        ("Demo flag", "choice"),
        ("Demo choice", "zero"),
    ] {
        press_with_link(&mut browser, origin, PressKey::Tab, &cancel).unwrap();
        wait_for_text(
            &mut browser,
            &format!("focus/{target}; keyup/Tab/{target}/true"),
        );
    }
    assert_eq!(
        press_with_link(&mut browser, "Zero editor", PressKey::Tab, &cancel),
        Err(DriverError::Stale)
    );
    let text = browser.snapshot().unwrap().text;
    assert!(!text.contains("focus/skip"), "{text}");
    assert!(!text.contains("click/"), "{text}");
    browser
        .navigate(&format!("{}/key-fixture-tab-negative", site.origin))
        .unwrap();
    assert_eq!(
        press_with_link(&mut browser, "First editor", PressKey::Tab, &cancel),
        Err(DriverError::Stale)
    );
    no_key_effects(&browser.snapshot().unwrap().text);
    browser
        .navigate(&format!("{}/key-fixture-tab-index-change", site.origin))
        .unwrap();
    assert_eq!(
        press_with_link(&mut browser, "First editor", PressKey::Tab, &cancel),
        Err(DriverError::InteractionInterrupted)
    );
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains("keydown/Tab/start/true")
            && !text.contains("focus/other")
            && !text.contains("keyup/Tab/"),
        "{text}"
    );
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !request.contains("/key-link-destination"))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_attests_forward_radio_groups_by_form_and_checked_state() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "tab-radio-groups", &cancel);
    for (origin, target) in [
        ("First editor", "between"),
        ("Middle editor", "selected"),
        ("Selected option", "first-option"),
        ("First option", "next"),
    ] {
        if origin == "Selected option" {
            assert_eq!(
                press_with_link(&mut browser, origin, PressKey::Space, &cancel),
                Err(DriverError::Stale)
            );
        }
        press_with_link(&mut browser, origin, PressKey::Tab, &cancel).unwrap();
        wait_for_text(
            &mut browser,
            &format!("focus/{target}; keyup/Tab/{target}/true"),
        );
    }
    let text = browser.snapshot().unwrap().text;
    assert!(!text.contains("focus/unchecked"), "{text}");
    assert!(!text.contains("focus/second-choice"), "{text}");
    assert!(!text.contains("click/"), "{text}");
    browser
        .navigate(&format!("{}/key-fixture-tab-radio-change", site.origin))
        .unwrap();
    assert_eq!(
        press_with_link(&mut browser, "First editor", PressKey::Tab, &cancel),
        Err(DriverError::InteractionInterrupted)
    );
    let text = browser.snapshot().unwrap().text;
    assert!(text.contains("keydown/Tab/start/true"), "{text}");
    assert!(!text.contains("focus/unchecked") && !text.contains("keyup/Tab/"), "{text}");
    no_writes(&site);
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_activation_keys_preserve_text_and_exact_button_defaults() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "text", &cancel);
    press(&mut browser, "Draft editor", "Enter", &cancel).unwrap();
    press(&mut browser, "Draft editor", "Space", &cancel).unwrap();
    let text = browser.snapshot().unwrap().text;
    for event in [
        "keydown/Enter/start/true",
        "keypress/Enter/start/true",
        "keyup/Enter/start/true",
        "edit/insertLineBreak/start/true",
        "keydown/literal-space/start/true",
        "keypress/literal-space/start/true",
        "keyup/literal-space/start/true",
        "edit/insertText/start/true",
    ] {
        assert!(text.contains(event), "{event}: {text}");
    }
    browser
        .navigate(&format!("{}/key-fixture-button", site.origin))
        .unwrap();
    press(&mut browser, "Preview panel", "Enter", &cancel).unwrap();
    press(&mut browser, "Preview panel", "Space", &cancel).unwrap();
    let text = browser.snapshot().unwrap().text;
    assert_eq!(text.matches("click/start/true/0").count(), 2, "{text}");
    assert!(
        text.contains("click/start/true/0; keyup/Enter/start/true"),
        "{text}"
    );
    assert!(
        text.ends_with("keyup/literal-space/start/true; click/start/true/0"),
        "{text}"
    );
    browser
        .navigate(&format!("{}/key-fixture-cancelled", site.origin))
        .unwrap();
    for key in ["Enter", "Space"] {
        press(&mut browser, "Preview panel", key, &cancel).unwrap();
    }
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains("keyup/Enter/start/true") && text.contains("keyup/literal-space/start/true"),
        "{text}"
    );
    assert!(!text.contains("click/"), "{text}");
    browser
        .navigate(&format!("{}/key-fixture-cancelled-release", site.origin))
        .unwrap();
    press(&mut browser, "Preview panel", "Space", &cancel).unwrap();
    let text = browser.snapshot().unwrap().text;
    assert!(
        text.contains("keyup/literal-space/start/true") && !text.contains("click/"),
        "{text}"
    );

    browser
        .navigate(&format!("{}/key-fixture-form", site.origin))
        .unwrap();
    assert_eq!(
        press(&mut browser, "Draft editor", "Enter", &cancel),
        Err(DriverError::SelectorDenied)
    );
    no_key_effects(&browser.snapshot().unwrap().text);
    no_writes(&site);
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_pins_the_next_focus_and_never_releases_to_a_redirected_element() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "tab", &cancel);
    let source = reference(&mut browser, "First editor", &cancel);
    assert_eq!(
        browser.press_observed_with_guard(
            &source,
            PressKey::parse("Tab").unwrap(),
            &cancel,
            &|proof| proof.label != "Next editor",
            &|| true,
        ),
        Err(DriverError::Denied)
    );
    no_key_effects(&browser.snapshot().unwrap().text);
    press(&mut browser, "First editor", "Tab", &cancel).unwrap();
    wait_for_text(
        &mut browser,
        "keydown/Tab/start/true; focus/next; keyup/Tab/next/true",
    );

    for page in [
        "tab-cancel",
        "tab-scripted",
        "tab-private",
        "tab-retarget",
        "tab-shadow",
        "tab-order",
    ] {
        browser
            .navigate(&format!("{}/key-fixture-{page}", site.origin))
            .unwrap();
        let result = press(&mut browser, "First editor", "Tab", &cancel);
        let text = browser.snapshot().unwrap().text;
        match page {
            "tab-cancel" => {
                assert_eq!(result, Ok(()));
                assert!(
                    text.contains("keydown/Tab/start/true; keyup/Tab/start/true"),
                    "{text}"
                );
            }
            "tab-scripted" => {
                assert_eq!(result, Ok(()));
                assert!(
                    text.contains("keydown/Tab/start/true; focus/next; keyup/Tab/next/true"),
                    "{text}"
                );
            }
            "tab-retarget" => {
                assert_eq!(result, Err(DriverError::InteractionInterrupted));
                assert!(text.contains("keydown/Tab/start/true"), "{text}");
                assert!(!text.contains("keyup/Tab/"), "{text}");
                assert!(!text.contains("focus/protected"), "{text}");
            }
            _ => {
                assert_eq!(result, Err(DriverError::Stale));
                no_key_effects(&text);
            }
        }
    }
    no_writes(&site);
}
