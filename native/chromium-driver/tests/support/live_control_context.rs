use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use adl_chromium_driver::{BrowserOptions, Chromium, DriverError, SemanticElement};

use super::{Fixture, wait_for_text};

pub(super) const PAGE: &str = r#"<!doctype html><title>Control context fixture</title>
<link rel="icon" href="data:,">
<div role="dialog" aria-labelledby="t"><h2 id="t">Delete this item?</h2><button type="button">OK</button></div>
<div role="alertdialog"><h2>削除しますか？</h2><button type="button">はい</button></div>
<dialog open aria-label="Welcome" id="welcome"><button type="button">Continue</button></dialog>
<button type="button">Yes</button>
<form role="search"><input type="text" name="x" aria-label="Find"><button type="button">Submit query</button></form>
<form><input type="text" name="notes" id="notes" aria-label="Notes"><button type="button">Submit form</button></form>
<form><input type="search" aria-label="Lookup"><button type="button">Submit lookup</button></form>
<input type="text" aria-label="API key">
<label for="pin">暗証番号</label><input id="pin" aria-label="Reference">
<p id="state">waiting</p>
<script>
  setInterval(() => fetch('/switch').then(r => r.text()).then(text => {
    if (text !== 'on' || state.textContent === 'flipped') return;
    document.querySelector('#welcome').setAttribute('aria-label', 'Delete this item?');
    document.querySelector('#notes').setAttribute('aria-label', 'API key');
    state.textContent = 'flipped';
  }).catch(() => {}), 50);
</script>"#;

fn open(site: &Fixture, cancel: &AtomicBool) -> Chromium {
    let executable = std::path::PathBuf::from(std::env::var_os("ADL_TEST_CHROMIUM").unwrap());
    let options = BrowserOptions {
        allowed_origins: vec![site.origin.clone()],
        allow_loopback: true,
        javascript: true,
        ..BrowserOptions::default()
    };
    Chromium::open_scoped_with_trusted_click(
        &executable,
        &format!("{}/context-fixture", site.origin),
        &options,
        false,
        cancel,
    )
    .unwrap_or_else(|error| panic!("open: {error:?}"))
}

fn element(elements: &[SemanticElement], label: &str) -> SemanticElement {
    elements
        .iter()
        .find(|element| element.label == label)
        .unwrap_or_else(|| panic!("{label}"))
        .clone()
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_observation_carries_dialog_search_and_label_facts() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, &cancel);
    let elements = browser.observe_semantics_with_cancel(&cancel).unwrap().elements;
    let dialogs = [
        ("OK", Some("Delete this item?")),
        ("はい", Some("削除しますか？")),
        ("Continue", Some("Welcome")),
        ("Yes", None),
    ];
    for (label, dialog) in dialogs {
        assert_eq!(element(&elements, label).dialog.as_deref(), dialog, "{label}");
    }
    let searching = [
        ("Submit query", true),
        ("Submit lookup", true),
        ("Submit form", false),
        ("Yes", false),
    ];
    for (label, expected) in searching {
        assert_eq!(element(&elements, label).search_form, expected, "{label}");
    }
    assert!(element(&elements, "API key").hints.iter().any(|hint| hint == "API key"));
    // The visible label text of a field is a hint even when its own name is ordinary.
    assert!(element(&elements, "Reference").hints.iter().any(|hint| hint == "暗証番号"));

    // The policy receives the facts that were observed for the control.
    let facts = RefCell::new(Vec::new());
    let allow = |access: adl_chromium_driver::ControlAccess<'_>| {
        facts.borrow_mut().push((access.dialog.map(str::to_owned), access.search_form));
        true
    };
    let ok = element(&elements, "OK").reference;
    browser.click_observed_with_policy_guard(&ok, &cancel, &allow, &|| true).unwrap();
    assert_eq!(facts.borrow().as_slice(), [(Some("Delete this item?".to_owned()), false)]);
    browser.observe_semantics_with_cancel(&cancel).unwrap();
    let submit = element(&browser.observe_semantics_with_cancel(&cancel).unwrap().elements, "Submit query");
    browser.click_observed_with_policy_guard(&submit.reference, &cancel, &allow, &|| true).unwrap();
    assert_eq!(facts.borrow().last(), Some(&(None, true)));
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_changed_dialog_name_or_field_label_fails_closed_before_dispatch() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, &cancel);
    let elements = browser.observe_semantics_with_cancel(&cancel).unwrap().elements;
    let proceed = element(&elements, "Continue");
    let notes = element(&elements, "Notes");
    assert_eq!(proceed.dialog.as_deref(), Some("Welcome"));
    // The refusal of a secret-looking field is the caller's policy decision at dispatch.
    let secret = element(&elements, "API key");
    assert_eq!(
        browser.fill_observed_with_policy_guard(&secret.reference, "x", &cancel, &|_| false, &|| true),
        Err(DriverError::Denied)
    );
    site.replace_link.store(true, Ordering::Release);
    wait_for_text(&mut browser, "flipped");
    let called = RefCell::new(false);
    let allow = |_: adl_chromium_driver::ControlAccess<'_>| {
        *called.borrow_mut() = true;
        true
    };
    assert_eq!(
        browser.click_observed_with_policy_guard(&proceed.reference, &cancel, &allow, &|| true),
        Err(DriverError::Stale)
    );
    assert_eq!(
        browser.fill_observed_with_policy_guard(&notes.reference, "x", &cancel, &allow, &|| true),
        Err(DriverError::Stale)
    );
    assert!(!*called.borrow());
    // A fresh observation sees the new facts.
    let elements = browser.observe_semantics_with_cancel(&cancel).unwrap().elements;
    assert_eq!(element(&elements, "Continue").dialog.as_deref(), Some("Delete this item?"));
    let relabelled = elements.iter().filter(|element| element.label == "API key").count();
    assert_eq!(relabelled, 2);
}
