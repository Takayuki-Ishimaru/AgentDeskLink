use std::sync::atomic::AtomicBool;

use adl_chromium_driver::{BrowserOptions, Chromium, ControlAccess, DriverError, PressKey};

use super::{Fixture, wait_for_text};

/// Pages whose sequential focus order crosses shadow trees and nested
/// documents. Every key and focus notification the page receives is appended
/// to the receipt paragraph of the main document.
pub(super) const PAGE: &str = r#"<!doctype html><title>Focus scope fixture</title>
<link rel="icon" href="data:,">
<style>input,button{display:block;width:180px;margin:12px 0}iframe{display:block;width:260px;height:96px;border:0}</style>
<main id="fixture"></main><p id="receipt">Waiting for input</p>
<script>
const path=location.pathname.slice('/focus-fixture-'.length);
const inner='<style>input,button{display:block;width:180px;margin:12px 0}</style>';
const first='<input id="start" aria-label="First editor">';
const next='<input id="next" aria-label="Next editor">';
const radio=(name,id,label,extra='')=>'<input type="radio" name="'+name+'" id="'+id+'" aria-label="'+label+'" '+extra+'>';
const markup={
    'shadow-order':first+'<div id="host"><input id="light" aria-label="Slotted editor"><input id="unslotted" slot="missing" aria-label="Unslotted editor"></div><div id="delegate" tabindex="0"></div>'+next+'<div id="stop" tabindex="0"></div><input id="last" aria-label="Last editor">',
    'shadow-retarget':first+'<div id="host"></div>'+next,
    'shadow-inner-retarget':'<div id="host"></div>'+next,
    'closed-elsewhere':'<div id="host"></div>'+first+next+'<div id="tail"></div>',
    'frame':first+'<iframe id="frame" srcdoc=\''+inner+'<input id="inside" aria-label="Frame editor"><input id="second" aria-label="Second frame editor">\'></iframe>'+next,
    'frame-retarget':first+'<iframe id="frame"></iframe>'+next,
    'frame-cross':first+next+'<iframe id="frame" sandbox srcdoc="<input>"></iframe><input id="last" aria-label="Last editor">',
    'radio-indexed':first+radio('pick','ranked','Ranked option','tabindex="2"')+radio('pick','chosen','Chosen option','checked')+
        radio('pick','removed','Removed option','tabindex="-1"')+'<input id="middle" aria-label="Middle editor">'+
        radio('free','unreachable','Unreachable option','tabindex="-1"')+radio('free','free-first','Free option')+radio('free','free-second','Second free option')+
        radio('gone','gone-checked','Disabled option','checked disabled')+radio('gone','gone-first','Remaining option')+radio('gone','gone-second','Other remaining option')+next,
    'radio-mixed':first+radio('free','late','Late option')+radio('free','early','Early option','tabindex="1"')+next
};
fixture.innerHTML=markup[path];
const events=[];
const heard=new WeakSet();
const add=text=>{events.push(text);receipt.textContent=events.join('; ');};
const origin=event=>event.composedPath()[0];
let rewrite=()=>{};
// A focus move inside one shadow tree is only announced inside that tree.
const watch=root=>{
    for(const type of ['keydown','keyup','focusin']) root.addEventListener(type,event=>{
        if(heard.has(event)) return;
        heard.add(event);
        if(type==='focusin') return add('focus/'+origin(event).id);
        add(type+'/'+event.key+'/'+origin(event).id+'/'+event.isTrusted);
        if(type==='keydown') rewrite();
    });
};
const attach=(id,html,options={})=>{
    const root=document.getElementById(id).attachShadow({mode:'open',...options});
    root.innerHTML=inner+html;
    watch(root);
    return root;
};
if(path==='shadow-order') {
    attach('host','<input id="ranked" tabindex="2" aria-label="Ranked editor"><input id="inner" aria-label="Inner editor"><slot></slot><button type="button" id="closing">Closing button</button>');
    attach('delegate','<input id="delegated" aria-label="Delegated editor">',{delegatesFocus:true});
    attach('stop','<input id="hosted" aria-label="Hosted editor">');
}
if(path==='shadow-retarget') {
    const root=attach('host','<input id="inner" aria-label="Inner editor">');
    rewrite=()=>{
        const injected=document.createElement('input');
        injected.id='injected';
        root.insertBefore(injected,root.getElementById('inner'));
    };
}
if(path==='shadow-inner-retarget') {
    const root=attach('host','<input id="start" aria-label="First editor"><input id="inner" aria-label="Inner editor">');
    root.getElementById('start').focus();
    rewrite=()=>{
        const injected=document.createElement('input');
        injected.id='injected';
        root.insertBefore(injected,root.getElementById('inner'));
    };
}
if(path==='closed-elsewhere') {
    for(const id of ['host','tail']) document.getElementById(id).attachShadow({mode:'closed'}).innerHTML='<input>';
}
const frame=document.getElementById('frame');
if(path==='frame') frame.addEventListener('load',()=>{watch(frame.contentDocument);add('ready/frame');});
if(path==='frame-retarget') {
    frame.contentDocument.body.innerHTML=inner+'<input id="inside" aria-label="Frame editor"><input id="trap" aria-label="Other frame editor">';
    watch(frame.contentDocument);
    rewrite=()=>{frame.contentDocument.getElementById('inside').tabIndex=-1;};
}
document.getElementById('start')?.focus();
watch(document);
</script>"#;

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
        &format!("{}/focus-fixture-{page}", site.origin),
        &options,
        false,
        cancel,
    )
    .unwrap_or_else(|error| panic!("open {page}: {error:?}"))
}

fn go(browser: &mut Chromium, site: &Fixture, page: &str) {
    browser
        .navigate(&format!("{}/focus-fixture-{page}", site.origin))
        .unwrap_or_else(|error| panic!("navigate {page}: {error:?}"));
}

fn press(
    browser: &mut Chromium,
    label: &str,
    key: PressKey,
    cancel: &AtomicBool,
) -> Result<(), DriverError> {
    let source = browser
        .observe_semantics_with_cancel(cancel)
        .unwrap()
        .elements
        .into_iter()
        .find(|element| element.label == label)
        .unwrap_or_else(|| panic!("{label} is not observed"))
        .reference;
    browser.press_observed_with_guard(&source, key, cancel, &|_: ControlAccess<'_>| true, &|| true)
}

/// Tab from each control and require the page to see focus and the key
/// release on exactly the attested destination.
fn tour(browser: &mut Chromium, steps: &[(&str, &str)], cancel: &AtomicBool) {
    for (origin, target) in steps {
        press(browser, origin, PressKey::Tab, cancel)
            .unwrap_or_else(|error| panic!("Tab from {origin}: {error:?}"));
        wait_for_text(
            browser,
            &format!("focus/{target}; keyup/Tab/{target}/true"),
        );
    }
}

fn text(browser: &mut Chromium) -> String {
    browser.snapshot().unwrap().text
}

/// A refusal before dispatch leaves the page without any new notification.
fn refused(browser: &mut Chromium, label: &str, cancel: &AtomicBool) {
    let before = text(browser);
    assert_eq!(
        press(browser, label, PressKey::Tab, cancel),
        Err(DriverError::Stale),
        "{label}"
    );
    assert_eq!(text(browser), before, "{label}");
}

/// The page rewrote the destination while the key was down: the release is
/// withheld and the page never hears focus arrive at the rewritten element.
fn interrupted(browser: &mut Chromium, cancel: &AtomicBool) {
    assert_eq!(
        press(browser, "First editor", PressKey::Tab, cancel),
        Err(DriverError::InteractionInterrupted)
    );
    let text = text(browser);
    assert!(text.contains("keydown/Tab/start/true"), "{text}");
    assert!(!text.contains("keyup/Tab/"), "{text}");
    for unexpected in ["focus/injected", "focus/inner", "focus/inside", "focus/trap", "focus/next"] {
        assert!(!text.contains(unexpected), "{text}");
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_follows_shadow_scopes_slots_and_delegated_focus() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "shadow-order", &cancel);
    let observed = browser.observe_semantics_with_cancel(&cancel).unwrap();
    for label in ["Inner editor", "Slotted editor", "Delegated editor"] {
        let element = observed
            .elements
            .iter()
            .find(|element| element.label == label)
            .unwrap_or_else(|| panic!("{label} is not observed"));
        // Tab is the only key that reaches a control inside a shadow tree.
        // The slotted control is the host's own child in the document.
        assert!(element.can_tab, "{label}");
        assert_eq!(element.can_press, label == "Slotted editor", "{label}");
    }
    assert!(
        observed.elements.iter().all(|element| element.label != "Unslotted editor"),
        "an unassigned child is not rendered"
    );
    let denied = observed
        .elements
        .iter()
        .find(|element| element.label == "First editor")
        .unwrap()
        .reference
        .clone();
    // The destination inside the shadow tree is authorized before dispatch.
    assert_eq!(
        browser.press_observed_with_guard(
            &denied,
            PressKey::Tab,
            &cancel,
            &|proof: ControlAccess<'_>| proof.label != "Ranked editor",
            &|| true,
        ),
        Err(DriverError::Denied)
    );
    assert!(!text(&mut browser).contains("keydown/"));
    tour(
        &mut browser,
        &[
            // The host's tree is entered at the host's position and orders its
            // own tabindex values; the slot yields to the host's light child.
            ("First editor", "ranked"),
            ("Ranked editor", "inner"),
            ("Inner editor", "light"),
            ("Slotted editor", "closing"),
            // A delegating host is not a stop: its first control is.
            ("Closing button", "delegated"),
            ("Delegated editor", "next"),
        ],
        &cancel,
    );
    // Other keys stay confined to the main document.
    assert_eq!(
        press(&mut browser, "Inner editor", PressKey::Enter, &cancel),
        Err(DriverError::Unsupported)
    );
    // A focusable host is the next stop itself, and it is not a control.
    refused(&mut browser, "Next editor", &cancel);
    let text = text(&mut browser);
    for unexpected in ["focus/unslotted", "focus/host", "focus/delegate", "focus/stop", "focus/hosted"] {
        assert!(text.split("; ").all(|event| event != unexpected), "{text}");
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_enters_and_leaves_a_same_origin_frame() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "frame", &cancel);
    wait_for_text(&mut browser, "ready/frame");
    let observed = browser.observe_semantics_with_cancel(&cancel).unwrap();
    let inside = observed
        .elements
        .iter()
        .find(|element| element.label == "Frame editor")
        .expect("the frame's control is observed");
    // A frame's control is filled like the page's own; only its keys stay Tab (never `press`).
    assert!(inside.can_tab && !inside.can_press && inside.can_fill);
    let source = observed
        .elements
        .iter()
        .find(|element| element.label == "First editor")
        .unwrap()
        .reference
        .clone();
    assert_eq!(
        browser.press_observed_with_guard(
            &source,
            PressKey::Tab,
            &cancel,
            &|proof: ControlAccess<'_>| proof.label != "Frame editor",
            &|| true,
        ),
        Err(DriverError::Denied)
    );
    assert!(!text(&mut browser).contains("keydown/"));
    tour(
        &mut browser,
        &[
            ("First editor", "inside"),
            ("Frame editor", "second"),
            ("Second frame editor", "next"),
        ],
        &cancel,
    );
    let text = text(&mut browser);
    assert_eq!(text.matches("keydown/Tab/").count(), 3, "{text}");
    assert_eq!(text.matches("keyup/Tab/").count(), 3, "{text}");
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_refuses_scopes_it_cannot_inspect_only_when_they_are_next() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    // Closed shadow roots before the source and after the destination.
    let mut browser = open(&site, "closed-elsewhere", &cancel);
    tour(&mut browser, &[("First editor", "next")], &cancel);
    refused(&mut browser, "Next editor", &cancel);
    // A sandboxed frame has an opaque origin and runs out of process.
    go(&mut browser, &site, "frame-cross");
    tour(&mut browser, &[("First editor", "next")], &cancel);
    refused(&mut browser, "Next editor", &cancel);
    let observed = browser.observe_semantics_with_cancel(&cancel).unwrap();
    assert_eq!(
        observed
            .elements
            .iter()
            .map(|element| element.label.as_str())
            .filter(|label| !label.is_empty())
            .collect::<Vec<_>>(),
        ["First editor", "Next editor", "Last editor"]
    );
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_aborts_when_the_page_rewrites_a_shadow_or_frame_destination() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    for page in ["shadow-retarget", "shadow-inner-retarget", "frame-retarget"] {
        let mut browser = open(&site, page, &cancel);
        interrupted(&mut browser, &cancel);
    }
}

#[test]
#[ignore = "requires ADL_TEST_CHROMIUM pointing at a sandbox-capable Chromium executable"]
fn native_tab_attests_radio_groups_with_mixed_tabindex_and_unusable_members() {
    let site = Fixture::open();
    let cancel = AtomicBool::new(false);
    let mut browser = open(&site, "radio-indexed", &cancel);
    tour(
        &mut browser,
        &[
            // The checked member is the group's only stop: tabindex=2 on an
            // unchecked member does not bring it forward.
            ("First editor", "chosen"),
            ("Chosen option", "middle"),
            // No member is checked: the first one that can take focus.
            ("Middle editor", "free-first"),
            // The checked member is disabled: the group has no checked stop.
            ("Free option", "gone-first"),
            ("Remaining option", "next"),
        ],
        &cancel,
    );
    let text = text(&mut browser);
    for unexpected in [
        "focus/ranked",
        "focus/removed",
        "focus/unreachable",
        "focus/free-second",
        "focus/gone-checked",
        "focus/gone-second",
    ] {
        assert!(!text.contains(unexpected), "{text}");
    }
    // The first member in focus order is the one with tabindex=1. Whether
    // the later member is still a stop depends on what the browser visited.
    go(&mut browser, &site, "radio-mixed");
    refused(&mut browser, "First editor", &cancel);
}
