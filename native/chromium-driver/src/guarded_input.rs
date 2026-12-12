//! Hover and key input for an ordinary scoped session, on any admitted origin.
//!
//! # Why hover and keys were bound to a loopback launch
//!
//! `hover` and `press` are the only element actions that reach the page as protocol input
//! (`Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`). The page sees them as trusted events:
//! the browser itself picks their target (the element under the point, the focused element), runs
//! their default action (a key activates a button, follows a link, submits a form, moves the
//! focus) and grants user activation. A DOM click, fill, check or select never leaves the isolated
//! script that proved its element; protocol input does, so a page could move another element under
//! the point or the focus between the proof and the event. The launches that offered protocol input
//! (`trusted_click`, `trusted_drag`, `compatibility_input`) therefore were limited to one literal
//! loopback HTTP origin named in a policy file, with no navigation reach, and carried four
//! protections that were installed at launch for that one origin:
//!
//! 1. the input guard (`drag_guard.js`, isolated world `adl-trusted-drag`) in every document of the
//!    session: it suppresses every trusted pointer, key, focus and `beforeinput` event that is not
//!    the armed one, at the proved element, at the proved point, in the proved phase;
//! 2. a document that cannot be reopened (`trusted_click::STABLE_DOCUMENT`): `document.open()`
//!    removes the listeners of the window in every world, the guard's included, without a new
//!    loader, so `open`, `write` and `writeln` always throw;
//! 3. no clipboard permission and no file chooser, which user activation would otherwise unlock;
//! 4. a headless browser, because a human's input in a visible window is indistinguishable from the
//!    armed event.
//!
//! None of this depends on the address being loopback. The limit was the scope of the grant (one
//! origin of a policy file), and protection 2 is too blunt for arbitrary sites: `document.write`
//! while a page is parsed is common and harmless there.
//!
//! # The guarded launch (`BrowserLaunch::guarded_input`)
//!
//! A managed session of the standard, ask and all-operations tiers is launched with
//! `guarded_input`. Clicks, fills, checks and selects stay DOM actions (so they can still be held
//! or contained, see `action_hold`); only `hover_observed_*` and `press_observed_*` use protocol
//! input, through exactly the code path of the loopback launches (`trusted_click.rs`,
//! `trusted_press.rs`). Every proof of that path is kept, for any origin:
//!
//! * the element is a published reference of the current revision, its label and (for a link) its
//!   destination are judged by the caller's `allow` before anything is armed, the selector and
//!   visibility checks run in the isolated world, and the loader is compared before and after each
//!   step (`check_dom_loader`);
//! * hover: the point is measured and hit-tested by the guard, re-measured before the move, and the
//!   receipt says the armed element saw the move;
//! * keys: the key is one of `PressKey` (anything else never reaches the driver), the target is the
//!   focused, published control, a Tab's destination is computed from the page's focus order, is
//!   itself published and allowed, and is pinned in its own document's guard; a focus move the page
//!   makes during the press interrupts it, and the receipt requires key-down and key-up at the
//!   pinned target;
//! * Enter on a link is a same-origin navigation to the exact, allowed address
//!   (`begin_link_navigation`); Enter in a field of a form of a holding session is captured like a
//!   click on the form's default button (`press_observed_for_page_write`); in a session that holds
//!   nothing that Enter is refused before any key, and the guard would suppress the click of an
//!   implicit submission anyway;
//! * the network is closed for the action as for every interaction: new reads are refused from the
//!   first protocol event on, and a write is refused unless it is the one held write of a capture;
//! * clipboard permissions are denied, file choosers are cancelled and downloads stay denied for
//!   the whole session; the mediator's sandbox and frame policy (`frame_policy`: only same-origin
//!   frames, so every document of the page runs the guard in this renderer) apply as before.
//!
//! What changes is protection 2. Instead of forbidding `document.open` forever, the page's own
//! world (`GUARDED_DOCUMENT` below) announces every `open`, `write` and `writeln` to the guard of
//! the document's window. The announcements are events at the window's `performance` object, whose
//! listeners a reopened document keeps and where the guard listened before any page script ran;
//! their types are a per-launch secret that only the two injected scripts know, so no page script
//! can hear, stop, answer or probe them:
//!
//! * before the call: while pointer or key input is armed in that document (an armed hover, press
//!   or Tab endpoint, or a Tab armed in another document that this one defers to) the guard cancels
//!   the announcement and the call throws `SecurityError`, exactly as the stable document does;
//! * after the call, before control returns to the page: the guard puts its window listeners back
//!   if the call removed them. They are back ahead of any listener the page adds afterwards, so the
//!   page can neither see nor stop an event before the guard has judged it. A `write` that would
//!   open the document could run the scripts it writes before it returns; the wrapper therefore
//!   first writes the empty string, which opens the document if anything does and runs nothing,
//!   restores the guard, and only then writes the text.
//!
//! A document that is not armed while another document of the page is (any key but Tab, a hover)
//! is covered the same way: its guard is never absent when a page script or an input event runs,
//! and an unarmed guard suppresses every trusted pointer and key event.
//!
//! A reopened document keeps its loader but has a new root element, which the guard and the proof
//! (`bind_dom_proof`) compare, so an action that was prepared before the page reopened its document
//! fails as stale before any input is sent.
//!
//! The session keeps its navigation reach (`cross_origin`): the guard and the document script are
//! installed for every new document of the session, whatever its origin, and carry no state from
//! one document to the next; what the caller may do on the new origin is decided per action.
//!
//! # What stays refused
//!
//! * A visible browser (`browserHeadless: false`) and a manual-handoff session: human input cannot
//!   be told from the armed event (protection 4). `guarded_input` fails the launch there, and the
//!   caller offers no hover or keys.
//! * A session without page script: there is no guard to prove anything.
//! * A session with a legacy selector allowlist: hover and keys stay with `compatibility_input`
//!   and its per-selector grant.
//! * Trusted pointer clicks and HTML5 drag: unchanged, loopback policy files only. A trusted click
//!   cannot be bound to the containment of one dispatch, so it could not be held.
//! * Everything the loopback path refuses: keys outside `PressKey`, modifiers, a target that is not
//!   focused, a Tab whose destination cannot be proved (closed shadow trees beyond the limit, a
//!   destination that is not published or not allowed), a key on a sensitive or consequential
//!   control, an Enter whose form has no usable default button or is not a plain form.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

/// Stands for the secret event type in `drag_guard.js` and `GUARDED_DOCUMENT`.
const NOTICE: &str = "__ADL_DOCUMENT_NOTICE__";

/// The page-world half of the reopened-document rule (see the module description). It is evaluated
/// in every new document before any page script, so no page script can keep the original methods.
const GUARDED_DOCUMENT: &str = r#"
(() => {
    'use strict';
    const notice = '__ADL_DOCUMENT_NOTICE__';
    const apply = Reflect.apply;
    const view = Reflect.getOwnPropertyDescriptor(Document.prototype, 'defaultView').get;
    const prevented = Reflect.getOwnPropertyDescriptor(Event.prototype, 'defaultPrevented').get;
    const timeline = Reflect.getOwnPropertyDescriptor(window, 'performance').get;
    const dispatch = EventTarget.prototype.dispatchEvent;
    const write = Document.prototype.write;
    const Notice = Event;
    const Refusal = DOMException;
    const cancelable = Object.freeze({__proto__: null, cancelable: true});
    for (const name of ['open', 'write', 'writeln']) {
        const original = Document.prototype[name];
        Object.defineProperty(Document.prototype, name, {
            configurable: false,
            writable: false,
            value(...parts) {
                const target = apply(view, this, []);
                if (!target) return apply(original, this, parts);
                const guard = apply(timeline, target, []);
                const opening = new Notice(notice, cancelable);
                apply(dispatch, guard, [opening]);
                if (apply(prevented, opening, [])) {
                    throw new Refusal('This document cannot be reopened while input is in progress.', 'SecurityError');
                }
                try {
                    if (name === 'open') return apply(original, this, parts);
                    // Opens the document if this call would, without running anything it writes.
                    apply(write, this, ['']);
                } finally {
                    apply(dispatch, guard, [new Notice(notice + '-done')]);
                }
                return apply(original, this, parts);
            },
        });
    }
})();
"#;

/// The two injected scripts of one launch, sharing one secret event type.
pub(crate) struct Scripts {
    /// `drag_guard.js`, for the isolated guard world of every document.
    pub(crate) guard: String,
    /// `GUARDED_DOCUMENT`, for the page's world of every document of a guarded launch.
    pub(crate) document: String,
}

impl Scripts {
    pub(crate) fn new() -> Self {
        // Two independently keyed SipHash states: 128 bits no page can predict.
        let secret = format!(
            "adl-document-{:016x}{:016x}",
            RandomState::new().hash_one(0x61646c_u64),
            RandomState::new().hash_one(0x646f63_u64)
        );
        Self {
            guard: include_str!("drag_guard.js").replace(NOTICE, &secret),
            document: GUARDED_DOCUMENT.replace(NOTICE, &secret),
        }
    }
}

impl crate::Chromium {
    /// Whether this session dispatches hover and key input: a launch with trusted clicks, a guarded
    /// launch without a selector allowlist, or compatibility input with one.
    pub(crate) fn dispatches_guarded_input(&self) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active.trusted_click
                || active.guarded_input && self.selector_controls.is_none()
                || active.compatibility_input && self.selector_controls.is_some()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_scripts_of_a_launch_share_a_secret_that_differs_between_launches() {
        let (first, second) = (Scripts::new(), Scripts::new());
        let secret = |script: &str| {
            let start = script.find("adl-document-").expect("a secret event type");
            script[start..start + "adl-document-".len() + 32].to_owned()
        };
        assert_eq!(secret(&first.guard), secret(&first.document));
        assert_ne!(secret(&first.guard), secret(&second.guard));
        for script in [&first.guard, &first.document, &second.guard, &second.document] {
            assert!(!script.contains(NOTICE));
            assert!(secret(script)["adl-document-".len()..].bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }
}
