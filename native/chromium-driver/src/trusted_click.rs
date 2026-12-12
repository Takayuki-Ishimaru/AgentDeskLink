use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use url::Url;

use crate::dom_interaction::{ControlAccess, Kind, OBJECT_GROUP, Proof, SelectorAction};
use crate::drag::{CLEANUP, Point, WORLD, authorized, guard_value, mouse_packet};
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

// document.open() clears the window's event listeners without a new browser loader.
pub(crate) const STABLE_DOCUMENT: &str = r#"
(() => {
    for (const name of ['open', 'write', 'writeln']) {
        Object.defineProperty(Document.prototype, name, {
            configurable: false,
            writable: false,
            value() {
                throw new DOMException('This browser session requires a stable document.', 'SecurityError');
            },
        });
    }
})();
"#;

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Preflight,
    Hover,
    Press,
    Release,
    Confirmed,
}

#[derive(Default)]
struct Progress {
    armed: bool,
    point: Option<Point>,
    phase: Phase,
    hover_only: bool,
}

impl Chromium {
    pub fn hover_observed_with_guard(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.hover_observed_with_policy_guard(
            reference,
            cancel,
            &|proof, destination| destination.is_none() && allow(proof),
            can_apply,
        )
    }

    /// Hover an observed button or same-origin link after checking its fresh label
    /// and, for anchors, the exact destination.
    pub fn hover_observed_with_policy_guard(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        if !self.dispatches_guarded_input() {
            return Err(Error::Unsupported);
        }
        self.trusted_pointer(reference, Kind::Hover, cancel, allow, can_apply)
    }

    pub(crate) fn trusted_click(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        self.trusted_pointer(
            reference,
            Kind::Click,
            cancel,
            &|proof, _| allow(proof),
            can_apply,
        )
    }

    fn trusted_pointer(
        &mut self,
        reference: &str,
        kind: Kind,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let proof = self.published_interaction(reference, kind, until, cancel)?;
        if !allow(
            proof.access(None),
            proof.target_url.as_ref(),
        ) {
            return Err(Error::Denied);
        }
        let world = self.command(
            "Page.createIsolatedWorld",
            json!({"frameId":self.frame,"worldName":WORLD}),
            until,
            cancel,
        )?;
        let context = world["executionContextId"].as_i64().ok_or(Error::Stale)?;
        let mut progress = Progress {
            hover_only: kind == Kind::Hover,
            ..Progress::default()
        };
        let result = self.click_path(&proof, context, until, cancel, can_apply, &mut progress);
        if progress.phase == Phase::Release || self.finish_click(context, &progress).is_err() {
            self.close();
            return Err(Error::InteractionUncertain);
        }
        if progress.phase != Phase::Preflight {
            self.semantic_refs.clear();
            self.pending_form = None;
            if result.is_err() {
                return Err(Error::InteractionInterrupted);
            }
        }
        result
    }

    fn click_path(
        &mut self,
        proof: &Proof,
        context: i64,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
        progress: &mut Progress,
    ) -> Result<()> {
        let kind = if progress.hover_only {
            Kind::Hover
        } else {
            Kind::Click
        };
        let bound = self.bind_dom_proof(proof, context, kind, until, cancel)?;
        // A control below the fold has no hit-test point: scroll it into view first (a native scroll,
        // no page function), as the DOM action path does. The measurement below proves it again.
        check(until, cancel)?;
        self.active
            .as_mut()
            .ok_or(Error::Browser)?
            .block_resource_reads();
        self.reveal_control(&bound, proof, until, cancel)?;
        let target = proof.target_url.as_ref().map_or("", Url::as_str);
        if progress.hover_only
            && let Some(selectors) = self.selector_guard(SelectorAction::Hover)
        {
            let verification =
                bound.guarded_arguments(proof, "measure_hover", target, Some(selectors), true)?;
            self.verify_pointer_selector(verification, until, cancel)?;
        }
        self.check_dom_loader(proof, until, cancel)?;
        progress.armed = true;
        let action = if progress.hover_only {
            "arm_hover"
        } else {
            "arm_click"
        };
        let args = bound.guarded_arguments(
            proof,
            action,
            target,
            self.selector_guard(SelectorAction::Hover),
            false,
        )?;
        let point = Point::from_value(&guard_value(self.command(
            "Runtime.callFunctionOn",
            args,
            until,
            cancel,
        )?)?)?;
        progress.point = Some(point);
        for (phase, step) in [
            (Phase::Hover, "hover"),
            (Phase::Press, "press"),
            (Phase::Release, "release"),
        ] {
            self.click_guard(context, step, until, cancel)?;
            self.check_dom_loader(proof, until, cancel)?;
            authorized(until, cancel, can_apply)?;
            if phase == Phase::Hover {
                self.active
                    .as_mut()
                    .ok_or(Error::Browser)?
                    .block_resource_reads();
            }
            progress.phase = phase;
            self.command(
                "Input.dispatchMouseEvent",
                mouse_packet(step, point),
                until,
                cancel,
            )?;
            if progress.hover_only {
                let hovered = self
                    .click_guard(context, "hover_receipt", until, cancel)?
                    .as_bool()
                    == Some(true);
                self.check_dom_loader(proof, until, cancel)?;
                return if hovered { Ok(()) } else { Err(Error::Stale) };
            }
        }
        let receipt = self.click_guard(context, "receipt", until, cancel)?;
        let clicked = receipt["clicked"]
            .as_bool()
            .ok_or(Error::InteractionUncertain)?;
        self.check_dom_loader(proof, until, cancel)?;
        progress.phase = Phase::Confirmed;
        if !clicked {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn finish_click(&mut self, context: i64, progress: &Progress) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(750);
        if progress.phase == Phase::Press {
            let point = progress.point.ok_or(Error::Browser)?;
            self.click_guard(context, "cleanup", until, &CLEANUP)?;
            self.command(
                "Input.dispatchMouseEvent",
                mouse_packet("release", point),
                until,
                &CLEANUP,
            )?;
        }
        if progress.armed {
            self.click_guard(context, "finish", until, &CLEANUP)?;
        }
        self.command(
            "Runtime.releaseObjectGroup",
            json!({"objectGroup":OBJECT_GROUP}),
            until,
            &CLEANUP,
        )?;
        Ok(())
    }

    fn click_guard(
        &mut self,
        context: i64,
        step: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        guard_value(self.command("Runtime.callFunctionOn", json!({
            "executionContextId":context,
            "functionDeclaration":"function (step) { return globalThis.adlTrustedClick(step); }",
            "arguments":[{"value":step}],"returnByValue":true,"silent":true,
        }), until, cancel)?)
    }
}
