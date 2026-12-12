//! Scrolling the nearest scrollable region of an observed control, one page step.
//!
//! The control is proved from a fresh capture like any other action (same document, same row), its
//! ancestors' dimensions are read in the isolated world of the document that owns it, the planner of
//! `adl-browser-runtime` picks the scroller, and the move is applied only if the same facts are read
//! again. Scrolling changes no data, so it is allowed in read-only sessions that run page script.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use adl_browser_runtime::dom_scroll::{Facts, Mode, PlanningError, plan_scroll};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::dom_interaction::{Kind, OBJECT_GROUP, Proof};
use crate::scroll::ScrollDirection;
use crate::{Chromium, DriverError as Error, NO_CANCEL, OPERATION, Result, check};

const SCROLL: &str = include_str!("scroll_region.js");
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reading {
    Ready { facts: Value },
    Stale,
    Applied { before: f64, after: f64 },
}

impl Chromium {
    /// Scroll the nearest scrollable region around an observed control by one page step. Returns
    /// whether anything moved; a region that cannot move at all is `not_scrollable`.
    pub fn scroll_observed_with_guard(
        &mut self,
        reference: &str,
        direction: ScrollDirection,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<bool> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !self.active.as_ref().is_some_and(|active| active.javascript) {
            return Err(Error::Unsupported);
        }
        let proof = self.published_interaction(reference, Kind::Scroll, until, cancel)?;
        let context = self.proof_world(&proof, "adl-dom-scroll", until, cancel)?;
        let outcome = self.scroll_region_in_world(&proof, context, direction, (until, cancel), can_apply);
        if outcome == Err(Error::InteractionUncertain) {
            self.close();
        } else if self
            .command(
                "Runtime.releaseObjectGroup",
                json!({"objectGroup":OBJECT_GROUP}),
                Instant::now() + CLEANUP_TIMEOUT,
                &NO_CANCEL,
            )
            .is_err()
        {
            self.close();
            if outcome.is_ok() {
                return Err(Error::InteractionUncertain);
            }
        }
        outcome
    }

    fn scroll_region_in_world(
        &mut self,
        proof: &Proof,
        context: i64,
        direction: ScrollDirection,
        budget: (Instant, &AtomicBool),
        can_apply: &impl Fn() -> bool,
    ) -> Result<bool> {
        let (until, cancel) = budget;
        let object = self.resolve_interaction_node(proof.node, context, until, cancel)?;
        let request = |request: Value| {
            json!({
                "functionDeclaration":SCROLL,"objectId":object,
                "arguments":[{"value":proof.script_url()},{"value":request}],
                "returnByValue":true,"silent":true,
            })
        };
        let observed = self.command("Runtime.callFunctionOn", request(Value::Null), until, cancel)?;
        let facts = match reading(observed, Error::Stale)? {
            Reading::Ready { facts } => facts,
            _ => return Err(Error::Stale),
        };
        let parsed: Facts = serde_json::from_value(facts.clone()).map_err(|_| Error::Stale)?;
        let plan = plan_scroll(Mode::Region, direction, &parsed).map_err(|error| match error {
            PlanningError::Unscrollable => {
                crate::warnings::set_reason(crate::warnings::NOT_SCROLLABLE);
                Error::Unsupported
            }
            PlanningError::Limited => Error::Limit,
        })?;
        self.check_dom_loader(proof, until, cancel)?;
        check(until, cancel)?;
        if !can_apply() {
            return Err(Error::Cancelled);
        }
        check(until, cancel)?;
        let apply = request(json!({"plan":serde_json::to_value(&plan).map_err(|_| Error::Browser)?,"facts":facts}));
        // A scroll listener or newly visible content can initiate requests after dispatch.
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        let previous = active.replace_resource_read_block(true);
        let reply = self
            .command("Runtime.callFunctionOn", apply, until, cancel)
            .map_err(|_| Error::InteractionUncertain)?;
        let moved = match reading(reply, Error::InteractionUncertain)? {
            Reading::Stale => {
                self.active
                    .as_mut()
                    .ok_or(Error::InteractionUncertain)?
                    .replace_resource_read_block(previous);
                return Err(Error::Stale);
            }
            Reading::Applied { before, after } if before.abs() <= f64::from(i32::MAX) && after.abs() <= f64::from(i32::MAX) => {
                before != after
            }
            _ => return Err(Error::InteractionUncertain),
        };
        self.semantic_refs.clear();
        self.pending_form = None;
        self.check_dom_loader(proof, until, cancel)
            .map_err(|_| Error::InteractionUncertain)?;
        Ok(moved)
    }
}

fn reading(mut reply: Value, error: Error) -> Result<Reading> {
    if reply.get("exceptionDetails").is_some() {
        return Err(error);
    }
    serde_json::from_value(reply["result"]["value"].take()).map_err(|_| error)
}
