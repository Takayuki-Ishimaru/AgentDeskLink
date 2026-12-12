//! Held page writes, held form submissions and contained Delete controls.
//!
//! # What may leave the page
//!
//! The mediator refuses every write the page sends. The only exception is **one same-origin write
//! per action**, and only in a tier that can decide it (`holds_page_writes`): the write that the
//! dispatch of a click, fill, check or select itself sent is paused in the browser with its exact
//! bytes, described to a human (`page_write::describe`: method, path, query and every field, secrets
//! masked) and sent by the driver only after the decision. A write to another origin, a second
//! write, a multipart or oversized body, and a write a timer sends later are refused and reported
//! (`request_not_approvable`, `method_requires_approval`, `background_write_blocked`).
//!
//! * `ask` tier: the action returns `status: "pending"` with the request id; `adl_commit` sends the
//!   write once the approval host says approved (prepare, then commit).
//! * all-operations tier (`sends_page_writes_at_once`): the same paused, bound request becomes a
//!   pending approval that no host decides and is committed at once through the same commit path
//!   (`commit_decision`), and the action returns `status: "sent"`.
//! * every other tier: nothing is held; the write is refused and the result says `write_blocked`.
//!
//! # Form submission by a click
//!
//! In a holding tier the session is opened with form attempts allowed, so a submit button of a
//! plain same-origin `POST` form (urlencoded, no `formaction`/`formtarget`, no `target`) is a
//! clickable control. The click is dispatched: the page's own submit handlers run and a form the
//! page handles itself (`preventDefault`) is an ordinary click. A real submission is the action's
//! one write: the browser's navigation is aborted (the document stays), and the exact bytes the
//! browser encoded are held, summarized and approved exactly like a fetch write. After approval the
//! driver sends them and reports the HTTP status; the response is not rendered (navigate or observe
//! afterwards). Proof that the submission is the action's: it is a main-frame `Document` write to
//! the URL the clicked button's form posts to, read by the trusted isolated script before the
//! click, inside the action's capture window. Multipart forms, submit buttons with form overrides
//! and submissions a timer makes are refused before or at dispatch and never sent.
//!
//! # Other submissions of a form
//!
//! * **Enter in a text field** (`adl_act press`, where the session has keys, in a holding tier): the
//!   browser answers Enter with a click on the form's default button, so the press is judged and held
//!   like a click on that button. The default button is determined by the HTML rule (the first submit
//!   button of the form in tree order); a form without one, with a disabled one, with form overrides
//!   on it, with an image button, or that is not a plain same-origin form is refused before any key
//!   is sent. The key guard lets exactly that one click through, at that button, from this press. The
//!   same action again (the same field and Enter) is the same request while it is held, like a click.
//!   Enter in a field outside a form, and every other key, are ordinary presses.
//! * **A script's `form.submit()` / `requestSubmit()` in the click handler of the clicked
//!   `<button type="button">`** of that form: held only when the driver proves that the browser
//!   announced the submission while the click's own dispatch ran (a timer's never does), that it is the
//!   only one, and that the held bytes are what the control's form encodes; otherwise it stays
//!   `request_not_approvable`.
//! * **GET forms** are navigations, not writes: a same-origin GET submission by a click on a submit
//!   button, by Enter, or by a proved script is aborted in the page and run by the engine as an
//!   ordinary navigation of the session (`config.allowed_url`, same origin, the driver's navigation
//!   rules), reply `navigated: true`. Nothing is held and no approval is asked: `adl_act navigate`
//!   already reaches any same-origin address with any query without one, so asking here would protect
//!   nothing, and the data cannot go anywhere a navigation could not. A held write is withdrawn by it
//!   like by any navigation. A navigation that the server answers without content (HTTP 204/205)
//!   leaves the page and the session where they are and reports a `no_content` warning once.
//! * **The standard tier** (`admits_form_gets`: it clicks but cannot decide a write) treats GET forms
//!   the same way and only them: the session is opened with form attempts allowed, a click or Enter on
//!   a plain same-origin GET form (no password or file field, no `formaction`/`formtarget`, no
//!   script-made submission) runs as a navigation, `navigated: true`. A POST form's button is clicked
//!   and its submission is aborted and reported as the blocked write it is (`write_blocked`,
//!   `method_requires_approval`); any other form is refused before dispatch. A write the same click
//!   sends by script is refused as in every other standard click.
//!
//! # Delete containment
//!
//! A click is executed without approval, with the network closed, exactly when all of these hold:
//! the control is a `<button type="button">` (never a link or a submit button); its label, field
//! name and enclosing dialog classify as consequential **only** through a Delete/Remove verb
//! (`action_classifier::is_containable`: reasons `Label` or `Dialog`, never the deny list, a link
//! verdict or a download); no label reads as a secret or carries private text; the session is not
//! driven by trusted pointer input. Every other consequential control stays refused before dispatch.
//! Containment means: new reads and writes of the page are refused by the mediator, and a
//! navigation the control starts is aborted with the document left in place, until the next DOM
//! interaction or navigation. In a holding tier the control's one same-origin write is held like any
//! other. The result carries `contained: true`, the `contained_action` notice, every refused request
//! as a warning, and `blocked_reason` when the control needed the network: `requires_ask_mode` (a
//! write this tier cannot hold), `request_not_approvable` (a write no tier can hold), or
//! `contained_request_blocked` (a read or a navigation). Later attempts show in the next observation.
//!
//! # State machine of a held write
//!
//! `Idle -> Held -> (Sent | Denied | Expired | Withdrawn) -> Idle`. `Held` exists while the session's
//! pending approval is a page write, its ticket is live, its originating task has not withdrawn it
//! and the driver still holds the paused bytes (`live_hold`). Events in `Held`:
//!
//! | event | effect |
//! |---|---|
//! | the same action again (same control, same kind and value) | nothing is dispatched and no second request is made; the same request id comes back with its current status. A denial, expiry or withdrawal reported by the approval host ends the hold here and the action fails without a dispatch. |
//! | another DOM action (click, fill, check, select, hover, press, scroll) | it runs uncaptured; the hold stays. A write it sends is refused and its result names `approval_pending_other_action`; a submit button is refused before dispatch. |
//! | an observation that sees a changed page | the revision advances; the hold stays (the bytes are fixed and bound to the document). |
//! | navigation, drag, gesture | the hold is withdrawn (`invalidated`) and the paused request aborted. |
//! | the page gives the request up, or the document is replaced | the driver drops the hold; the next action, observation or commit withdraws the approval. |
//! | `adl_close`, session expiry, engine stop | the hold is withdrawn and the paused request aborted; nothing is sent. |
//! | approval expiry (ticket or the 60 s hold) | commit fails `E_STALE_STATE`, the request is aborted, status `expired`. |
//! | `adl_commit` approved | sent exactly once (the binding is claimed before the first byte); a second commit is stale. |
//! | `adl_commit` denied | nothing is sent, the page sees its request fail, status `denied`. |
//! | cancellation of the originating task | the watch is withdrawn; a commit that races it loses the claim and sends nothing. |
//!
//! Crossings: a commit re-checks withdrawal, ticket lifetime, the session lease, the document loader
//! and the binding immediately before the first byte, so whichever of cancel/expiry/navigation/close
//! wins, a late approval sends nothing; an approval that wins sends once and the later event finds
//! `Idle`. Everything unprovable (an unknown control identity, a hold the driver no longer has, an
//! approval host that cannot be reached) is treated as not held or not approved.

use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use adl_chromium_driver::{Chromium, ControlAccess, DriverError, PageWritePreview, PressKey};
use adl_engine_core::action_classifier::{self, ActionFacts, ActionKind, DialogFacts};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    APPROVAL_DENIED, Backend, CANCELLED, ConfirmationWatch, ControlAction, Decision, Engine, Failure,
    PAGE_WRITE_APPROVAL_UNAVAILABLE, PAGE_WRITE_UNAPPROVABLE, PRIVACY_BLOCKED, Pending,
    PendingAction, Reply, STALE, Session, TARGET, UNSUPPORTED, WRITE_UNCERTAIN, access_is_sensitive,
    approval_tombstone, cancel_page_write, contains_private_text_with, failure_detail, new_ticket,
    page_write, pending_reply, permits_control, permits_link, INTERNAL,
};
use crate::config::ActionLabels;

pub(super) const PENDING_OTHER: &str = "approval_pending_other_action";
const CONTAINED_ACTION: &str = "contained_action";

/// What the engine does with an interaction while it looks at an earlier hold.
pub(super) enum Gate {
    /// The identical action: this is its answer, nothing is dispatched.
    Same(Reply),
    /// Nothing is held: run the interaction and capture its one write.
    Capture,
    /// Another action while a write is held: run it uncaptured and keep the hold.
    Plain,
}

/// Identifies "the same action": the control (document loader and node), the kind and the value.
fn action_key(identity: Option<[u8; 32]>, interaction: &ControlAction<'_>) -> Option<[u8; 32]> {
    let identity = identity?;
    let mut hash = Sha256::new();
    hash.update(identity);
    match interaction {
        ControlAction::Click => hash.update([0]),
        ControlAction::Fill(text) => {
            hash.update([1]);
            hash.update(text.as_bytes());
        }
        ControlAction::Check(checked) => hash.update([2, u8::from(*checked)]),
        ControlAction::Select(value) => {
            hash.update([3]);
            hash.update(value.unwrap_or_default().as_bytes());
        }
    }
    Some(hash.finalize().into())
}

/// Identifies "the same key press": the field (document loader and node) and Enter.
fn press_key(identity: Option<[u8; 32]>) -> Option<[u8; 32]> {
    let identity = identity?;
    let mut hash = Sha256::new();
    hash.update(identity);
    hash.update([4]);
    Some(hash.finalize().into())
}

fn classify_all(proof: &ControlAccess<'_>, action: ActionKind, lists: &ActionLabels) -> Option<bool> {
    let mut facts = ActionFacts {
        tag: "input".into(),
        input_type: String::new(),
        name: String::new(),
        submitter_name: String::new(),
        search_form: proof.search_form,
        link: None,
        dialog: proof.dialog.map(|name| DialogFacts { name: name.to_owned() }),
    };
    let mut consequential = false;
    for name in [Some(proof.label), proof.field_name].into_iter().flatten() {
        if contains_private_text_with(name, lists.allow_personal) {
            return None;
        }
        facts.name.clear();
        facts.name.push_str(name);
        let verdict = action_classifier::classify(&facts, action, lists);
        if verdict.consequential {
            if !action_classifier::is_containable(&facts, action, &verdict) {
                return None;
            }
            consequential = true;
        }
    }
    Some(consequential)
}

/// Whether a click on this control is consequential only through a verb that may stay in the
/// session. A control that is ordinary, sensitive, private, deny-listed or consequential for any
/// other reason is not containable.
pub(super) fn containable(proof: &ControlAccess<'_>, lists: &ActionLabels) -> bool {
    proof.option.is_none()
        && !access_is_sensitive(proof)
        && proof.dialog.is_none_or(|name| !contains_private_text_with(name, lists.allow_personal))
        && classify_all(proof, ActionKind::Click, lists) == Some(true)
}

fn copy<'a>(proof: &ControlAccess<'a>) -> ControlAccess<'a> {
    ControlAccess {
        label: proof.label,
        field_name: proof.field_name,
        option: proof.option,
        hints: proof.hints,
        dialog: proof.dialog,
        search_form: proof.search_form,
    }
}

/// A click outside a holding tier: an ordinary control is clicked as before; a control that is
/// refused only for a containable verb is clicked with the network closed.
pub(super) fn click_or_contain(
    driver: &mut Chromium,
    element_id: &str,
    cancelled: &AtomicBool,
    lists: &ActionLabels,
    private: &Cell<bool>,
    contained: &Cell<bool>,
    guard: &impl Fn() -> bool,
) -> Result<(), DriverError> {
    let candidate = Cell::new(false);
    let first = driver.click_observed_with_policy_guard(
        element_id,
        cancelled,
        &|proof| {
            if access_is_sensitive(&proof) {
                private.set(true);
                return false;
            }
            candidate.set(containable(&proof, lists));
            permits_control(proof, ActionKind::Click, lists)
        },
        guard,
    );
    if !(matches!(first, Err(DriverError::Denied)) && candidate.get()) {
        return first;
    }
    // Nothing was dispatched. The second pass proves the same facts again on a fresh capture.
    match driver.click_observed_contained(
        element_id,
        cancelled,
        &|proof| containable(&proof, lists),
        guard,
        false,
    ) {
        Ok(_) => {
            contained.set(true);
            Ok(())
        }
        // Trusted pointer input cannot be contained: the control stays refused.
        Err(DriverError::Unsupported) => Err(DriverError::Denied),
        Err(error) => Err(error),
    }
}

/// Adds what a reader needs to the result of an action that ran contained or beside a held write.
pub(super) fn annotate(reply: &mut Value, holding_tier: bool) {
    let blocks: Vec<(String, Option<String>, Option<String>)> = reply["warnings"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter(|warning| warning.get("message").is_none())
                .map(|warning| {
                    (
                        warning["code"].as_str().unwrap_or_default().to_owned(),
                        warning["resource_type"].as_str().map(str::to_owned),
                        warning["method"].as_str().map(str::to_owned),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let write = |method: &Option<String>| {
        method
            .as_deref()
            .is_some_and(|method| !matches!(method, "GET" | "HEAD"))
    };
    if reply.get("pending_request_id").is_some()
        && reply["status"] == "applied"
        && blocks.iter().any(|(_, _, method)| write(method))
    {
        push_notice(
            reply,
            PENDING_OTHER,
            "This action's write was blocked because an earlier write of this session is still waiting for a human decision. Wait for it with adl_approvals and commit it, or let it expire, then repeat this action.",
        );
    }
    if reply["contained"] != true {
        return;
    }
    let action = |kind: &Option<String>| {
        kind.as_deref()
            .is_some_and(|kind| matches!(kind, "document" | "xhr" | "fetch" | "eventsource" | "websocket"))
    };
    let unapprovable = blocks.iter().any(|(code, _, method)| {
        write(method) && (holding_tier || code != "method_requires_approval")
    });
    let held_elsewhere = blocks.iter().any(|(_, _, method)| write(method));
    let reason = if unapprovable {
        Some("request_not_approvable")
    } else if held_elsewhere {
        Some("requires_ask_mode")
    } else if blocks.iter().any(|(_, kind, _)| action(kind)) {
        Some("contained_request_blocked")
    } else {
        None
    };
    if let Some(reason) = reason {
        reply["blocked_reason"] = json!(reason);
    }
}

pub(super) fn push_notice(reply: &mut Value, code: &str, message: &str) {
    let notice = json!({"code":code,"count":1,"message":message});
    match reply["warnings"].as_array_mut() {
        Some(list) => list.insert(0, notice),
        None => reply["warnings"] = json!([notice]),
    }
}

/// The notice of a contained action, for results whose window refused nothing.
pub(super) fn contained_notice(reply: &mut Value) {
    if reply["contained"] == true
        && !reply["warnings"]
            .as_array()
            .is_some_and(|list| list.iter().any(|warning| warning["code"] == CONTAINED_ACTION))
    {
        push_notice(
            reply,
            CONTAINED_ACTION,
            "This control ran with the network closed to new requests: only requests the page was already making go on, and anything new is left out. A later attempt shows in the next observation.",
        );
    }
}

impl Engine {
    /// Whether this tier can decide a write a page sends: writes are enabled and either an
    /// approval host is attached (`ask`) or the workspace granted all operations.
    pub(super) fn holds_page_writes(&self) -> bool {
        self.config.forms && (self.config.broker.is_some() || self.sends_page_writes_at_once())
    }

    /// Whether a click or Enter may submit a plain same-origin GET form: the tier clicks but has no
    /// way to decide a write (the standard tier). The submission is a navigation, like a link.
    pub(super) fn admits_form_gets(&self) -> bool {
        self.config.browser_dom_actions && !self.holds_page_writes()
    }

    /// The all-operations tier: the held, bound, single same-origin write of an action is sent at
    /// once instead of waiting for a human. This is the one place that reads the tier.
    pub(super) fn sends_page_writes_at_once(&self) -> bool {
        self.config.all_operations
    }

    /// The binding of the page write this session holds right now, if every proof of it stands.
    fn live_hold(&self, session: &Session) -> Option<[u8; 32]> {
        let pending = session.pending.as_ref()?;
        let PendingAction::PageWrite(binding) = pending.action else {
            return None;
        };
        let Backend::Browser { driver, .. } = &session.backend else {
            return None;
        };
        (pending.ticket.live() && !pending.watch.is_withdrawn() && driver.holds_page_write(&binding))
            .then_some(binding)
    }

    /// After something changed the page or its revision: a held write that still stands is kept,
    /// every other pending approval is withdrawn as before.
    pub(super) fn retire_pending_after_change(&self, session: &mut Session) {
        if self.live_hold(session).is_none() {
            session.held_action = None;
            self.invalidate_pending(session, STALE);
        }
    }

    /// The reply of an applied interaction; it names the request that is still waiting, if any.
    pub(super) fn applied_reply(&self, id: &str, session: &Session, contained: bool) -> Value {
        let mut reply =
            json!({"ok":true,"session_id":id,"status":"applied","revision":session.revision});
        if contained {
            reply["contained"] = json!(true);
        }
        if self.live_hold(session).is_some()
            && let Some(pending) = &session.pending
        {
            reply["pending_request_id"] = json!(pending.ticket.id);
        }
        reply
    }

    /// Looks at an earlier hold before an interaction of a holding tier is dispatched.
    pub(super) fn held_write_gate(
        &self,
        session: &mut Session,
        element_id: &str,
        interaction: &ControlAction<'_>,
        cancelled: &AtomicBool,
    ) -> Gate {
        self.gate_for(session, cancelled, |driver| {
            action_key(driver.control_identity(element_id), interaction)
        })
    }

    /// The same look at an earlier hold, for Enter pressed in a field.
    pub(super) fn held_press_gate(
        &self,
        session: &mut Session,
        element_id: &str,
        cancelled: &AtomicBool,
    ) -> Gate {
        self.gate_for(session, cancelled, |driver| press_key(driver.control_identity(element_id)))
    }

    fn gate_for(
        &self,
        session: &mut Session,
        cancelled: &AtomicBool,
        identify: impl FnOnce(&Chromium) -> Option<[u8; 32]>,
    ) -> Gate {
        let page_write = session
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.action, PendingAction::PageWrite(_)));
        if !page_write {
            session.held_action = None;
            return Gate::Capture;
        }
        if self.live_hold(session).is_none() {
            // Expired, withdrawn, or given up by the page: the approval ends before anything runs.
            session.held_action = None;
            self.invalidate_pending(session, STALE);
            return Gate::Capture;
        }
        let key = match &session.backend {
            Backend::Browser { driver, .. } => identify(driver.as_ref()),
            Backend::Desktop(_) => None,
        };
        if key.is_none() || key != session.held_action {
            return Gate::Plain;
        }
        Gate::Same(self.same_action_reply(session, cancelled))
    }

    fn same_action_reply(&self, session: &mut Session, cancelled: &AtomicBool) -> Reply {
        let pending = session.pending.as_ref().ok_or(STALE)?;
        let withdrawn = pending.watch.is_withdrawn();
        // An approval host that cannot answer decides nothing: the request stays as it was.
        let status = self
            .pending_status(pending, false, cancelled)
            .unwrap_or("pending");
        let mut reply = pending_reply(&pending.ticket, session.revision, status);
        reply["session_id"] = json!(session.id);
        reply["already_pending"] = json!(true);
        match status {
            "denied" | "expired" | "invalidated" => {
                session.held_action = None;
                self.settle_approval_status(session, status, withdrawn);
                Err(match status {
                    "denied" => APPROVAL_DENIED,
                    _ if withdrawn => CANCELLED,
                    _ => STALE,
                })
            }
            _ => Ok(reply),
        }
    }

    /// Runs one interaction of a holding tier with nothing held, and decides its one write.
    pub(super) fn interact_capturing(
        &self,
        id: &str,
        session: &mut Session,
        element_id: &str,
        interaction: ControlAction<'_>,
        cancelled: &AtomicBool,
        watch: Option<&mut Option<ConfirmationWatch>>,
    ) -> Reply {
        let lease = session.lease.deadline().ok_or(TARGET)?;
        let Backend::Browser { driver, .. } = &mut session.backend else {
            return Err(UNSUPPORTED);
        };
        let key = action_key(driver.control_identity(element_id), &interaction);
        let lists = &self.config.action_labels;
        let labels_allow_grant = Cell::new(false);
        let private = Cell::new(false);
        let contained = Cell::new(false);
        let kind = match interaction {
            ControlAction::Click => ActionKind::Click,
            ControlAction::Fill(_) => ActionKind::Other,
            ControlAction::Check(_) => ActionKind::Check,
            ControlAction::Select(_) => ActionKind::Select,
        };
        let policy = |proof: ControlAccess<'_>| {
            if access_is_sensitive(&proof) {
                private.set(true);
                return false;
            }
            labels_allow_grant.set(
                !action_classifier::is_money_like(proof.label)
                    && proof
                        .field_name
                        .is_none_or(|name| !action_classifier::is_money_like(name)),
            );
            // A fill names no action: only the secret check applies, as without holding.
            kind == ActionKind::Other || permits_control(proof, kind, lists)
        };
        let guard = || self.check(cancelled).is_ok() && Instant::now() < lease;
        let result: Result<Option<PageWritePreview>, DriverError> = match interaction {
            ControlAction::Click => {
                let candidate = Cell::new(false);
                let first = driver.click_observed_for_page_write(
                    element_id,
                    cancelled,
                    &|proof| {
                        candidate.set(!access_is_sensitive(&proof) && containable(&proof, lists));
                        policy(copy(&proof))
                    },
                    &guard,
                );
                if matches!(first, Err(DriverError::Denied)) && candidate.get() && !private.get() {
                    let second = driver.click_observed_contained(
                        element_id,
                        cancelled,
                        &|proof| {
                            labels_allow_grant.set(false);
                            containable(&proof, lists)
                        },
                        &guard,
                        true,
                    );
                    if second.is_ok() {
                        contained.set(true);
                    }
                    match second {
                        Err(DriverError::Unsupported) => Err(DriverError::Denied),
                        other => other,
                    }
                } else {
                    first
                }
            }
            ControlAction::Fill(text) => {
                driver.fill_observed_for_page_write(element_id, text, cancelled, &policy, &guard)
            }
            ControlAction::Check(checked) => {
                driver.check_observed_for_page_write(element_id, checked, cancelled, &policy, &guard)
            }
            ControlAction::Select(Some(value)) => {
                driver.select_observed_for_page_write(element_id, value, cancelled, &policy, &guard)
            }
            ControlAction::Select(None) => return Err(super::INVALID),
        };
        if private.get()
            && matches!(result, Err(DriverError::Denied | DriverError::SelectorDenied))
        {
            return Err(PRIVACY_BLOCKED);
        }
        let preview = self.finish_browser_interaction(id, session, result, cancelled)?;
        self.captured_outcome(
            id,
            session,
            key,
            preview,
            labels_allow_grant.get(),
            contained.get(),
            lease,
            cancelled,
            watch,
        )
    }

    /// Enter pressed in a field, with nothing held: the press runs with its one write (the
    /// submission of the field's form) captured, and the write is decided like a click's.
    pub(super) fn press_capturing(
        &self,
        id: &str,
        session: &mut Session,
        element_id: &str,
        cancelled: &AtomicBool,
        watch: Option<&mut Option<ConfirmationWatch>>,
    ) -> Reply {
        let lease = session.lease.deadline().ok_or(TARGET)?;
        let Backend::Browser { driver, .. } = &mut session.backend else {
            return Err(UNSUPPORTED);
        };
        let key = press_key(driver.control_identity(element_id));
        let lists = &self.config.action_labels;
        let private = Cell::new(false);
        // Enter on a button or a link is the activation of that control, judged like a click on it.
        let kind = if driver.press_activates(element_id) {
            ActionKind::Click
        } else {
            ActionKind::ActivatePress
        };
        // The field and the default button are both judged: neither may be money-like for a grant.
        let grant = Cell::new(true);
        let allow = |proof: ControlAccess<'_>, destination: Option<&url::Url>| {
            if access_is_sensitive(&proof) {
                private.set(true);
                return false;
            }
            match destination {
                Some(url) => self.config.permits(url) && permits_link(proof, url, lists),
                None => {
                    grant.set(
                        grant.get()
                            && !action_classifier::is_money_like(proof.label)
                            && proof
                                .field_name
                                .is_none_or(|name| !action_classifier::is_money_like(name)),
                    );
                    permits_control(proof, kind, lists)
                }
            }
        };
        let guard = || self.check(cancelled).is_ok() && Instant::now() < lease;
        let result =
            driver.press_observed_for_page_write(element_id, PressKey::Enter, cancelled, &allow, &guard);
        if private.get() && matches!(result, Err(DriverError::Denied | DriverError::SelectorDenied)) {
            return Err(PRIVACY_BLOCKED);
        }
        let preview = self.finish_browser_interaction(id, session, result, cancelled)?;
        self.captured_outcome(id, session, key, preview, grant.get(), false, lease, cancelled, watch)
    }

    /// What an interaction that was captured ends in: a write to decide, a GET form submission to
    /// run as a navigation, or nothing (an ordinary applied action).
    #[allow(clippy::too_many_arguments)]
    fn captured_outcome(
        &self,
        id: &str,
        session: &mut Session,
        key: Option<[u8; 32]>,
        preview: Option<PageWritePreview>,
        labels_allow_grant: bool,
        contained: bool,
        lease: Instant,
        cancelled: &AtomicBool,
        watch: Option<&mut Option<ConfirmationWatch>>,
    ) -> Reply {
        let Some(preview) = preview else {
            let navigation = match &mut session.backend {
                Backend::Browser { driver, .. } => driver.take_form_navigation(),
                Backend::Desktop(_) => None,
            };
            return match navigation {
                Some(url) => self.follow_form_navigation(id, session, &url, contained, cancelled),
                None => Ok(self.applied_reply(id, session, contained)),
            };
        };
        let result = self.decide_write(
            id,
            session,
            preview,
            labels_allow_grant,
            lease,
            cancelled,
            watch,
        );
        match &result {
            Ok(reply) if reply["status"] == "pending" => session.held_action = key,
            Ok(_) => session.held_action = None,
            Err(error) => {
                session.held_action = None;
                if session
                    .pending
                    .as_ref()
                    .is_some_and(|pending| matches!(pending.action, PendingAction::PageWrite(_)))
                {
                    self.invalidate_pending(session, Failure(error.0, error.1));
                } else {
                    cancel_page_write(session);
                }
            }
        }
        result.map(|mut reply| {
            if contained {
                reply["contained"] = json!(true);
            }
            reply
        })
    }

    /// A GET form submission is a navigation: it runs under the navigation rules of
    /// `adl_act navigate` (an address the configuration allows, in the session's origin).
    pub(super) fn follow_form_navigation(
        &self,
        id: &str,
        session: &mut Session,
        url: &url::Url,
        contained: bool,
        cancelled: &AtomicBool,
    ) -> Reply {
        let Backend::Browser { driver, origin } = &mut session.backend else {
            return Err(UNSUPPORTED);
        };
        let url = self
            .config
            .allowed_url(url.as_str())
            .filter(|url| url.origin().ascii_serialization() == *origin)
            .ok_or(failure_detail::ORIGIN_NOT_ALLOWED)?;
        if let Err(error) = driver.navigate_with_cancel(url.as_str(), cancelled) {
            // A partially applied navigation must not leave a usable stale view.
            driver.close();
            session.lease.revoke();
            self.invalidate_pending(session, STALE);
            self.visuals.drop_session(id);
            self.sessions.lock().map_err(|_| INTERNAL)?.remove(id);
            return Err(self.browser_failure(error, cancelled));
        }
        self.finish_browser_interaction(id, session, Ok::<(), DriverError>(()), cancelled)?;
        let mut reply = self.applied_reply(id, session, contained);
        reply["navigated"] = json!(true);
        Ok(reply)
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_write(
        &self,
        id: &str,
        session: &mut Session,
        preview: PageWritePreview,
        labels_allow_grant: bool,
        lease: Instant,
        cancelled: &AtomicBool,
        watch: Option<&mut Option<ConfirmationWatch>>,
    ) -> Reply {
        let Backend::Browser { origin, .. } = &session.backend else {
            return Err(UNSUPPORTED);
        };
        let (mut summary, disclosure) = page_write::describe_with(
            &preview.destination,
            preview.method(),
            preview.media(),
            preview.content_type(),
            preview.body(),
            origin,
            self.config.allow_personal_data,
        )
        .map_err(|_| PAGE_WRITE_UNAPPROVABLE)?;
        if self.config.browser_site_grants
            && self.config.origins.contains(origin)
            && labels_allow_grant
            && summary["risk"] == "consequential"
            && !action_classifier::is_money_like_url(preview.destination.as_str())
        {
            summary["grant"] = json!({"scope":"site_writes","origin":origin});
        }
        // What the page asked to send, not the id of this attempt: the same request, repeated, is
        // the same key.
        let mut content = Vec::new();
        for field in [
            preview.destination.as_str().as_bytes(),
            preview.method().as_bytes(),
            preview.content_type().unwrap_or_default().as_bytes(),
            preview.body(),
        ] {
            content.extend_from_slice(&(field.len() as u64).to_be_bytes());
            content.extend_from_slice(field);
        }
        let key = approval_tombstone::key("write", &content);
        if let Some(request) = session.act.tombstones.denied(&key, Instant::now()) {
            return Err(failure_detail::with_request(failure_detail::APPROVAL_DENIED_AGAIN, request));
        }
        let mut ticket = new_ticket(id, session.revision, &preview.binding);
        ticket.limit_to(preview.deadline.min(lease));
        let pending =
            Pending::new(&self.tasks, ticket, PendingAction::PageWrite(preview.binding)).keyed(key);
        let queued = pending.watch.clone();
        let (mut reply, decision) = self
            .store_pending(session, pending, summary, disclosure, cancelled)
            .map_err(|_| PAGE_WRITE_APPROVAL_UNAVAILABLE)?;
        if self.sends_page_writes_at_once() {
            // All-operations tier: the same held, bound, single same-origin request goes through
            // the commit of the state machine (claim, ticket, lease, document and binding checks);
            // only the human decision is replaced by the workspace grant.
            return self.commit_decision(session, None, cancelled);
        }
        if decision.is_some_and(Decision::approved_by_site_grant) {
            return self
                .commit_decision(session, decision, cancelled)
                .map_err(|error| {
                    if error.0 == WRITE_UNCERTAIN.0 {
                        error
                    } else {
                        PAGE_WRITE_APPROVAL_UNAVAILABLE
                    }
                });
        }
        if let Some(watch) = watch {
            if !queued.defer_until_attached() {
                return Err(PAGE_WRITE_APPROVAL_UNAVAILABLE);
            }
            *watch = Some(queued);
        }
        reply["session_id"] = json!(id);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists(allow: &[&str], deny: &[&str]) -> ActionLabels {
        ActionLabels {
            lists: adl_engine_core::action_classifier::LabelLists {
                allow: allow.iter().map(|label| (*label).to_owned()).collect(),
                deny: deny.iter().map(|label| (*label).to_owned()).collect(),
            },
            unrestricted: false,
            allow_personal: false,
        }
    }

    fn access<'a>(label: &'a str, dialog: Option<&'a str>, hints: &'a [String]) -> ControlAccess<'a> {
        ControlAccess { label, field_name: None, option: None, hints, dialog, search_form: false }
    }

    #[test]
    fn only_a_delete_verb_alone_is_containable() {
        let none = lists(&[], &[]);
        for label in ["Delete Buy milk", "Remove from view", "削除", "Delete"] {
            assert!(containable(&access(label, None, &[]), &none), "{label}");
        }
        // The confirm button of a Delete dialog inherits the dialog's verdict and its containment.
        assert!(containable(&access("OK", Some("Delete this item?"), &[]), &none));
        for label in ["Delete and send", "Purchase", "Log in", "Delete account and pay", "Go", "Save"] {
            assert!(!containable(&access(label, None, &[]), &none), "{label}");
        }
        assert!(!containable(&access("OK", Some("Send this message?"), &[]), &none));
        // The deny list keeps Delete gated; the allow list makes it ordinary (no containment needed).
        assert!(!containable(&access("Delete Buy milk", None, &[]), &lists(&[], &["Delete"])));
        assert!(!containable(&access("Delete Buy milk", None, &[]), &lists(&["Delete"], &[])));
        // A control that reads as a secret is never dispatched, contained or not.
        let hints = ["password".to_owned()];
        assert!(!containable(&access("Delete", None, &hints), &none));
        assert!(!containable(&access("Delete me@example.com", None, &[]), &none));
    }

    #[test]
    fn the_same_action_is_the_same_control_kind_and_value() {
        let control = Some([7; 32]);
        let other = Some([8; 32]);
        let click = action_key(control, &ControlAction::Click);
        assert!(click.is_some());
        assert_eq!(click, action_key(control, &ControlAction::Click));
        assert_ne!(click, action_key(other, &ControlAction::Click));
        assert_ne!(click, action_key(control, &ControlAction::Check(true)));
        assert_ne!(
            action_key(control, &ControlAction::Check(true)),
            action_key(control, &ControlAction::Check(false))
        );
        assert_ne!(
            action_key(control, &ControlAction::Fill("a")),
            action_key(control, &ControlAction::Fill("b"))
        );
        assert_ne!(
            action_key(control, &ControlAction::Fill("a")),
            action_key(control, &ControlAction::Select(Some("a")))
        );
        // An unknown control is never "the same": the action is treated as another one.
        assert_eq!(action_key(None, &ControlAction::Click), None);
    }

    #[test]
    fn a_contained_result_names_why_the_network_was_needed() {
        let block = |code: &str, kind: &str, method: &str| json!({"code":code,"count":1,"resource_type":kind,"method":method});
        let result = |warnings: Vec<Value>| {
            let mut reply = json!({"ok":true,"status":"applied","contained":true});
            if !warnings.is_empty() {
                reply["warnings"] = json!(warnings);
            }
            reply
        };
        let mut local = result(Vec::new());
        contained_notice(&mut local);
        annotate(&mut local, false);
        assert_eq!(local["warnings"][0]["code"], "contained_action");
        assert!(local.get("blocked_reason").is_none());
        contained_notice(&mut local);
        assert_eq!(local["warnings"].as_array().unwrap().len(), 1);

        let mut write = result(vec![block("method_requires_approval", "xhr", "DELETE")]);
        annotate(&mut write, false);
        assert_eq!(write["blocked_reason"], "requires_ask_mode");
        let mut elsewhere = result(vec![block("origin_not_allowed", "xhr", "POST")]);
        annotate(&mut elsewhere, false);
        assert_eq!(elsewhere["blocked_reason"], "request_not_approvable");
        let mut ask = result(vec![block("request_not_approvable", "xhr", "POST")]);
        annotate(&mut ask, true);
        assert_eq!(ask["blocked_reason"], "request_not_approvable");
        for kind in ["xhr", "document"] {
            let mut read = result(vec![block("contained_request_blocked", kind, "GET")]);
            annotate(&mut read, false);
            assert_eq!(read["blocked_reason"], "contained_request_blocked");
        }
        let mut image = result(vec![block("contained_request_blocked", "image", "GET")]);
        annotate(&mut image, false);
        assert!(image.get("blocked_reason").is_none());

        // An ordinary result is left alone; another action beside a hold names the pending request.
        let mut ordinary = json!({"ok":true,"status":"applied","warnings":[block("method_requires_approval", "xhr", "POST")]});
        annotate(&mut ordinary, true);
        assert_eq!(ordinary["warnings"].as_array().unwrap().len(), 1);
        let mut beside = json!({"ok":true,"status":"applied","pending_request_id":"r",
            "warnings":[block("method_requires_approval", "xhr", "POST")]});
        annotate(&mut beside, true);
        assert_eq!(beside["warnings"][0]["code"], "approval_pending_other_action");
        let mut quiet = json!({"ok":true,"status":"applied","pending_request_id":"r"});
        annotate(&mut quiet, true);
        assert!(quiet.get("warnings").is_none());
    }
}
