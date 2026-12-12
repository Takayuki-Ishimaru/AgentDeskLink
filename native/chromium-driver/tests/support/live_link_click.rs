use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use adl_chromium_driver::{
    BrowserLaunch, BrowserOptions, Chromium, ControlAccess, DriverError, SelectorAction,
    SelectorRule,
};
use url::Url;

use super::{Fixture, wait_for_text};

pub(super) const SOURCE: &str = r#"<!doctype html><title>Scoped anchors</title>
<link rel="icon" href="data:,">
<style>#covered {position:absolute;left:20px;top:200px;width:150px}
#overlay {position:absolute;left:15px;top:195px;width:160px;height:35px;z-index:9}</style>
<a id="prevented" href="/link-destination">Prevented link</a>
<a id="ordinary" href="/link-destination">Ordinary link</a>
<a id="denied" href="/link-destination">Denied link</a>
<a id="substitution" href="/link-destination">Substitution link</a>
<a id="nested" href="/link-destination">Nested link</a>
<a id="same" href="/link-destination">Same target nested link</a>
<a id="covered" href="/link-destination">Covered link</a><div id="overlay"></div>
<div style="position:absolute;left:400px;top:300px;width:300px;font:16px monospace">
<span style="display:inline-block;width:250px">filler</span><a id="wrapped" href="/link-destination">Wrapped link across lines</a></div>
<p id="receipt">No click yet</p>
<script>
const mark = event => receipt.textContent = event.target.id + ' observed ' + event.isTrusted;
prevented.addEventListener('click', event => {
    mark(event);
    event.preventDefault();
    fetch('/link-forbidden-get').catch(() => {});
    fetch('/link-forbidden-post', {method:'POST',body:'fixture'}).catch(() => {});
});
ordinary.addEventListener('click', event => {
    mark(event);
    sessionStorage.setItem('anchor-receipt', receipt.textContent);
});
covered.addEventListener('click', mark);
wrapped.addEventListener('click', event => {
    mark(event);
    event.preventDefault();
});
denied.addEventListener('click', mark);
substitution.addEventListener('click', event => {
    mark(event);
    event.preventDefault();
    location.href = event.target.href;
});
nested.addEventListener('click', event => {
    mark(event);
    event.preventDefault();
    ordinary.click();
});
let nestedSame = false;
window.addEventListener('click', event => {
    if (event.target !== same || nestedSame) return;
    nestedSame = true;
    same.dispatchEvent(new MouseEvent('click', {bubbles:true, cancelable:true, composed:true}));
    event.preventDefault();
    event.stopImmediatePropagation();
}, true);
</script>"#;

pub(super) const DESTINATION: &str = r#"<!doctype html><title>Authorized destination</title>
<link rel="icon" href="data:,"><p>Authorized destination</p><p id="receipt"></p>
<script>receipt.textContent = sessionStorage.getItem('anchor-receipt') || 'No anchor receipt';</script>"#;

fn open(fixture: &Fixture, cancel: &AtomicBool) -> Chromium {
    let executable = PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let options = BrowserOptions {
        allowed_origins: vec![fixture.origin.clone()],
        javascript: true,
        allow_loopback: true,
        ..BrowserOptions::default()
    };
    let mut browser = Chromium::open_scoped_with_launch(
        &executable,
        &format!("{}/link-click", fixture.origin),
        &options,
        BrowserLaunch::default(),
        cancel,
    )
    .unwrap();
    browser
        .restrict_selector_controls(
            [
                "#prevented",
                "#ordinary",
                "#covered",
                "#substitution",
                "#nested",
                "#same",
                "#wrapped",
            ]
            .into_iter()
            .map(|selector| SelectorRule {
                selector: selector.into(),
                actions: vec![SelectorAction::Click],
            })
            .collect(),
        )
        .unwrap();
    browser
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

fn allow(_: ControlAccess<'_>, _: &Url) -> bool {
    true
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn restricted_link_click_preserves_handlers_prevention_and_hit_testing() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, &cancel);
    let covered = reference(&mut browser, "Covered link", &cancel);
    assert_eq!(
        browser.click_restricted_link_with_guard(&covered, &cancel, &allow, &|| true),
        Err(DriverError::Stale)
    );
    let denied = reference(&mut browser, "Denied link", &cancel);
    assert_eq!(
        browser.click_restricted_link_with_guard(&denied, &cancel, &allow, &|| true),
        Err(DriverError::SelectorDenied)
    );
    wait_for_text(&mut browser, "No click yet");
    let prevented = reference(&mut browser, "Prevented link", &cancel);
    browser
        .click_restricted_link_with_guard(&prevented, &cancel, &allow, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "prevented observed false");
    assert!(browser.snapshot().unwrap().url.ends_with("/link-click"));
    assert!(
        site.requests.lock().unwrap().iter().all(
            |entry| !entry.contains("/link-destination") && !entry.contains("/link-forbidden-")
        )
    );
    let ordinary = reference(&mut browser, "Ordinary link", &cancel);
    assert_eq!(
        browser.click_restricted_link_with_guard(&ordinary, &cancel, &allow, &|| false),
        Err(DriverError::Cancelled)
    );
    browser
        .click_restricted_link_with_guard(&ordinary, &cancel, &allow, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "ordinary observed false");
    assert!(
        browser
            .snapshot()
            .unwrap()
            .url
            .ends_with("/link-destination")
    );
    assert_eq!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry.starts_with("GET /link-destination "))
            .count(),
        1
    );
    browser.back_with_guard(&cancel, &|| true).unwrap();
    assert!(browser.snapshot().unwrap().url.ends_with("/link-click"));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn restricted_link_click_reaches_a_link_that_wraps_across_lines() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, &cancel);
    // The centre of this link's bounding box falls between its two lines, outside the link.
    let wrapped = reference(&mut browser, "Wrapped link across lines", &cancel);
    browser
        .click_restricted_link_with_guard(&wrapped, &cancel, &allow, &|| true)
        .unwrap();
    wait_for_text(&mut browser, "wrapped observed false");
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn restricted_link_click_denies_script_navigation_to_same_destination() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    for label in [
        "Substitution link",
        "Nested link",
        "Same target nested link",
    ] {
        let mut browser = open(&site, &cancel);
        let substitution = reference(&mut browser, label, &cancel);
        assert_eq!(
            browser.click_restricted_link_with_guard(&substitution, &cancel, &allow, &|| true),
            Err(DriverError::InteractionUncertain)
        );
    }
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("/link-destination"))
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn restricted_link_click_rechecks_authority_at_first_network_write() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, &cancel);
    let ordinary = reference(&mut browser, "Ordinary link", &cancel);
    let checks = AtomicUsize::new(0);
    let authority = || checks.fetch_add(1, Ordering::AcqRel) < 3;
    assert_eq!(
        browser.click_restricted_link_with_guard(&ordinary, &cancel, &allow, &authority),
        Err(DriverError::InteractionUncertain)
    );
    assert_eq!(checks.load(Ordering::Acquire), 4);
    assert!(
        site.requests
            .lock()
            .unwrap()
            .iter()
            .all(|entry| !entry.contains("/link-destination"))
    );
}
