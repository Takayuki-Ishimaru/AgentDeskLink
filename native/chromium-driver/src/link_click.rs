use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::{Value, json};
use url::Url;

use super::history::History;
use super::{Active, Navigation, Target};
use crate::cdp::{self, Cdp};
use crate::dom_interaction::{
    ControlAccess, Kind, OBJECT_GROUP, Proof, SelectorAction, interaction_status,
};
use crate::drag::authorized;
use crate::{Chromium, DriverError as Error, OPERATION, Result, string};

pub(super) struct PendingLink {
    url: Url,
    before: Option<History>,
    expect_default: bool,
    requested: bool,
    parked: Option<Value>,
    conflict: bool,
    keyboard: Option<KeyboardReceipt>,
}

struct KeyboardReceipt {
    context: i64,
    binding: String,
    attested: bool,
}

impl PendingLink {
    fn new(url: Url, before: Option<History>) -> Self {
        Self {
            url,
            before,
            expect_default: false,
            requested: false,
            parked: None,
            conflict: false,
            keyboard: None,
        }
    }

    pub(super) fn is_draining(&self) -> bool {
        !self.conflict
            && (self.requested != self.parked.is_some()
                || self.expect_default && !self.requested
                || self
                    .keyboard
                    .as_ref()
                    .is_some_and(|watch| watch.attested && !self.requested))
    }

    pub(super) fn is_attested_keyboard_navigation(&self) -> bool {
        self.requested
            && !self.conflict
            && self.keyboard.as_ref().is_some_and(|watch| watch.attested)
    }

    pub(super) fn observe(&mut self, event: &Value, target: Target<'_>) {
        let params = &event["params"];
        if event["sessionId"] != target.session {
            return;
        }
        if event["method"] == "Runtime.bindingCalled"
            && let Some(watch) = &mut self.keyboard
            && params["executionContextId"] == watch.context
            && params["name"] == watch.binding
        {
            if params["payload"] == "default" && !watch.attested {
                watch.attested = true;
            } else {
                self.conflict = true;
            }
        }
        if params["frameId"] != target.frame {
            return;
        }
        if event["method"] == "Page.frameRequestedNavigation" {
            if params["reason"] == "anchorClick"
                && params["disposition"] == "currentTab"
                && params["url"] == self.url.as_str()
                && !self.requested
                && self.keyboard.as_ref().is_none_or(|watch| watch.attested)
            {
                self.requested = true;
            } else {
                self.conflict = true;
            }
        }
        if event["method"] == "Page.navigatedWithinDocument" {
            self.conflict = true;
        }
    }

    pub(super) fn park(&mut self, event: &Value) -> bool {
        let request = &event["params"]["request"];
        if !self.conflict
            && self.parked.is_none()
            && request["method"] == "GET"
            && request["url"] == self.url.as_str()
            && request["hasPostData"] != true
            && request.get("postData").is_none()
            && request.get("postDataEntries").is_none()
        {
            self.parked = Some(event.clone());
            return true;
        }
        self.conflict = true;
        false
    }
}

impl Chromium {
    pub fn click_restricted_link_with_guard(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, &Url) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let until = Instant::now() + OPERATION;
        if self.selector_controls.is_none()
            || self.active.as_ref().is_none_or(|active| !active.javascript)
        {
            return Err(Error::Unsupported);
        }
        let proof = self.published_interaction(reference, Kind::Link, until, cancel)?;
        let target = proof.target_url.as_ref().ok_or(Error::Stale)?;
        let source = crate::scope::parse(&proof.url)?;
        if target.origin() != source.origin() || target == &source {
            return Err(Error::Denied);
        }
        if !allow(
            proof.access(None),
            target,
        ) {
            return Err(Error::SelectorDenied);
        }
        let world = self.command(
            "Page.createIsolatedWorld",
            json!({
                "frameId":self.frame,"worldName":"adl-link-click"
            }),
            until,
            cancel,
        )?;
        let context = world["executionContextId"].as_i64().ok_or(Error::Stale)?;
        let result = self.dispatch_link(&proof, target, context, until, cancel, can_apply);
        if result == Err(Error::InteractionUncertain) {
            self.close();
        } else {
            let _ = self.command(
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":OBJECT_GROUP}),
                until,
                cancel,
            );
        }
        result
    }

    fn dispatch_link(
        &mut self,
        proof: &Proof,
        target: &Url,
        context: i64,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let bound = self.bind_dom_proof(proof, context, Kind::Link, until, cancel)?;
        let make = |browser: &Chromium, verify| {
            bound.guarded_arguments(
                proof,
                "link_click",
                target.as_str(),
                browser.selector_guard(SelectorAction::Click),
                verify,
            )
        };
        let preflight = self.command("Runtime.callFunctionOn", make(self, true)?, until, cancel)?;
        link_status(&preflight)?;
        let args = make(self, false)?;
        self.begin_link_navigation(proof, target, until, cancel, can_apply, None)?;
        let reply = self
            .command("Runtime.callFunctionOn", args, until, cancel)
            .map_err(|_| Error::InteractionUncertain)?;
        self.finish_link_navigation(
            proof,
            link_status(&reply),
            until,
            cancel,
            can_apply,
            &|_| Ok(()),
        )
    }

    pub(crate) fn begin_link_navigation(
        &mut self,
        proof: &Proof,
        target: &Url,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
        keyboard: Option<(i64, &str)>,
    ) -> Result<()> {
        let source = crate::scope::parse(&proof.url)?;
        if target.origin() != source.origin() || target == &source {
            return Err(Error::Denied);
        }
        let before = self.read_history(until, cancel).ok();
        self.check_dom_loader(proof, until, cancel)?;
        authorized(until, cancel, can_apply)?;
        self.cancel_page_write();
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        active.scope.route(target.as_str(), true)?;
        authorized(until, cancel, can_apply)?;
        if active.link.is_some() {
            return Err(Error::Browser);
        }
        active.block_resource_reads();
        let mut pending = PendingLink::new(target.clone(), before);
        pending.keyboard = keyboard.map(|(context, binding)| KeyboardReceipt {
            context,
            binding: binding.to_owned(),
            attested: false,
        });
        active.link = Some(pending);
        Ok(())
    }

    pub(crate) fn keyboard_link_is_parked(
        &mut self,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        self.drain_link_events(until, cancel)?;
        let pending = self
            .active
            .as_ref()
            .and_then(|active| active.link.as_ref())
            .ok_or(Error::InteractionUncertain)?;
        if pending.conflict || pending.requested != pending.parked.is_some() {
            return Err(Error::InteractionUncertain);
        }
        Ok(pending.requested)
    }

    fn drain_link_events(&mut self, until: Instant, cancel: &AtomicBool) -> Result<()> {
        let active = self.active.as_mut().ok_or(Error::InteractionUncertain)?;
        let cdp = self.cdp.as_mut().ok_or(Error::InteractionUncertain)?;
        active
            .settle(
                cdp,
                Target {
                    session: &self.session,
                    frame: &self.frame,
                },
                until,
                cancel,
            )
            .map_err(|_| Error::InteractionUncertain)
    }

    pub(crate) fn finish_link_navigation(
        &mut self,
        proof: &Proof,
        status: Result<bool>,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
        before_release: &impl Fn(&mut Chromium) -> Result<()>,
    ) -> Result<()> {
        if let Ok(expect_default) = status {
            let active = self.active.as_mut().ok_or(Error::InteractionUncertain)?;
            active
                .link
                .as_mut()
                .ok_or(Error::InteractionUncertain)?
                .expect_default = expect_default;
            self.drain_link_events(until, cancel)?;
            before_release(self).map_err(|_| Error::InteractionUncertain)?;
        }
        let active = self.active.as_mut().ok_or(Error::InteractionUncertain)?;
        let pending = active.link.take().ok_or(Error::InteractionUncertain)?;
        let cdp = self.cdp.as_mut().ok_or(Error::InteractionUncertain)?;
        let frame = Target {
            session: &self.session,
            frame: &self.frame,
        };
        if pending.conflict
            || match status {
                Ok(expect_default) => {
                    pending.requested != expect_default
                        || pending.parked.is_some() != expect_default
                }
                Err(_) => pending.requested || pending.parked.is_some(),
            }
        {
            if let Some(parked) = &pending.parked {
                cdp.deny(parked).map_err(|_| Error::InteractionUncertain)?;
            }
            return Err(Error::InteractionUncertain);
        }
        status?;
        self.pending_form = None;
        if let Some(parked) = &pending.parked {
            if authorized(until, cancel, can_apply).is_err() {
                let _ = cdp.deny(parked);
                self.semantic_refs.clear();
                return Err(Error::InteractionUncertain);
            }
            let before_send = || authorized(until, cancel, can_apply);
            let Some((loader, http)) = active
                .complete_link(cdp, frame, &pending, until, cancel, &before_send)
                .map_err(|_| Error::InteractionUncertain)?
            else {
                // Answered without content: the document and its references stay.
                self.semantic_refs.invalidate();
                return Ok(());
            };
            self.semantic_refs.clear();
            self.current = Some((pending.url.to_string(), http));
            self.remember_navigation_transition(pending.before, &loader, "link", until, cancel);
        } else {
            self.semantic_refs.clear();
            self.check_dom_loader(proof, until, cancel)
                .map_err(|_| Error::InteractionUncertain)?;
        }
        Ok(())
    }
}

fn link_status(reply: &Value) -> Result<bool> {
    match interaction_status(reply)? {
        "applied" => Ok(true),
        "link_prevented" => Ok(false),
        "denied" => Err(Error::SelectorDenied),
        "stale" => Err(Error::Stale),
        _ => Err(Error::InteractionUncertain),
    }
}

impl Active {
    fn complete_link(
        &mut self,
        cdp: &mut Cdp,
        frame: Target<'_>,
        pending: &PendingLink,
        until: Instant,
        cancel: &AtomicBool,
        before_send: &impl Fn() -> Result<()>,
    ) -> Result<Option<(String, u16)>> {
        let url = &pending.url;
        let parked = pending.parked.as_ref().ok_or(Error::Browser)?;
        self.requests = 0;
        self.bytes = 0;
        let mut navigation = Navigation {
            expected: Some(url.clone()),
            redirect_origin: Some(url.origin()),
            redirects: 0,
            served: None,
            acknowledgements: BTreeSet::new(),
            exact: true,
            before_send: Some(before_send),
            keeps_document: true,
            no_content: false,
        };
        self.serve(cdp, frame, parked, Some(&mut navigation), until, cancel)?;
        if navigation.no_content {
            // The link's destination answered without content: the request was ended and the
            // browser keeps the page the click was made on.
            self.ledger.notice(crate::warnings::NO_CONTENT, crate::warnings::NO_CONTENT_NOTICE);
            return Ok(None);
        }
        let mut loader = None;
        let mut loaded = BTreeSet::new();
        loop {
            let message = cdp.receive(until, cancel)?;
            if message["id"]
                .as_u64()
                .is_some_and(|id| navigation.acknowledgements.remove(&id))
            {
                cdp::result(message)?;
            } else if message["method"] == "Fetch.requestPaused" {
                self.serve(cdp, frame, &message, None, until, cancel)?;
            } else if message["sessionId"] == frame.session {
                let params = &message["params"];
                let doc = &params["frame"];
                if message["method"] == "Page.frameNavigated" && doc["id"] == frame.frame {
                    if loader.is_some()
                        || doc["url"] != url.as_str()
                        || doc.get("unreachableUrl").is_some()
                    {
                        return Err(Error::Stale);
                    }
                    loader = Some(string(doc, "loaderId")?.to_owned());
                } else if params["frameId"] == frame.frame
                    && message["method"] == "Page.lifecycleEvent"
                    && params["name"] == "load"
                {
                    loaded.insert(string(params, "loaderId")?.to_owned());
                    if loaded.len() > 16 {
                        return Err(Error::Limit);
                    }
                }
            }
            if navigation.acknowledgements.is_empty()
                && let Some(loader) = loader.as_ref().filter(|entry| loaded.contains(*entry))
                && let Some((served, status)) = navigation.served.as_ref()
            {
                if served != url {
                    return Err(Error::Stale);
                }
                return Ok(Some((loader.clone(), *status)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_drain_waits_for_both_halves_of_uncanceled_default() {
        let url = Url::parse("http://127.0.0.1/next").unwrap();
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let event = json!({
            "method":"Page.frameRequestedNavigation","sessionId":"session",
            "params":{"frameId":"frame","reason":"anchorClick","disposition":"currentTab","url":url.as_str()}
        });
        let fetch = json!({"params":{"request":{"method":"GET","url":url.as_str()}}});
        for navigation_first in [false, true] {
            let mut pending = PendingLink::new(url.clone(), None);
            assert!(!pending.is_draining());
            pending.expect_default = true;
            assert!(pending.is_draining());
            if navigation_first {
                pending.observe(&event, target);
                assert!(pending.is_draining());
                assert!(pending.park(&fetch));
            } else {
                assert!(pending.park(&fetch));
                assert!(pending.is_draining());
                pending.observe(&event, target);
            }
            assert!(!pending.is_draining());
        }
    }

    #[test]
    fn keyboard_navigation_requires_the_scope_bound_receipt_before_request() {
        let url = Url::parse("http://127.0.0.1/next").unwrap();
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let make = || {
            let mut link = PendingLink::new(url.clone(), None);
            link.keyboard = Some(KeyboardReceipt {
                context: 7,
                binding: "receipt".into(),
                attested: false,
            });
            link
        };
        let binding = |context, payload| {
            json!({
                "method":"Runtime.bindingCalled","sessionId":"session",
                "params":{"executionContextId":context,"name":"receipt","payload":payload}
            })
        };
        let requested = json!({
            "method":"Page.frameRequestedNavigation","sessionId":"session",
            "params":{"frameId":"frame","reason":"anchorClick","disposition":"currentTab","url":url.as_str()}
        });
        let mut failed = make();
        failed.observe(&binding(8, "default"), target);
        failed.observe(&requested, target);
        assert!(failed.conflict && !failed.is_attested_keyboard_navigation());
        let mut admitted = make();
        admitted.observe(&binding(7, "default"), target);
        assert!(!admitted.is_attested_keyboard_navigation());
        admitted.observe(&requested, target);
        assert!(admitted.is_attested_keyboard_navigation() && admitted.is_draining());
        admitted.observe(&binding(7, "conflict"), target);
        assert!(admitted.conflict && !admitted.is_attested_keyboard_navigation());
    }
}
