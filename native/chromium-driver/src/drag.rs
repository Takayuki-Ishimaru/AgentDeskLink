use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::dom_interaction::OBJECT_GROUP;
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

const MAX_ITEMS: usize = 16;
const MAX_DATA: usize = 128 * 1024;
pub(crate) const WORLD: &str = "adl-trusted-drag";
pub(crate) static CLEANUP: AtomicBool = AtomicBool::new(false);

pub(crate) struct Proof {
    pub url: String,
    pub loader: String,
    pub source_node: u32,
    pub source_label: String,
    pub target_node: u32,
    pub target_label: String,
}

#[derive(Default)]
pub(crate) struct Interception {
    armed: bool,
    intercepted: bool,
    data: Option<Value>,
}

impl Interception {
    pub(crate) fn set_armed(&mut self, armed: bool) {
        *self = Self {
            armed,
            ..Self::default()
        };
    }

    pub(crate) fn record(&mut self, event: &mut Value, session: &str) -> Result<()> {
        if !self.armed
            || event["method"] != "Input.dragIntercepted"
            || event["sessionId"] != session
        {
            return Ok(());
        }
        if std::mem::replace(&mut self.intercepted, true) {
            return Err(Error::Stale);
        }
        let data = event["params"]["data"].take();
        check_payload(&data)?;
        self.data = Some(data);
        Ok(())
    }

    pub(crate) fn was_intercepted(&self) -> bool {
        self.intercepted
    }

    pub(crate) fn take(&mut self) -> Option<Value> {
        self.data.take()
    }
}

fn check_payload(data: &Value) -> Result<()> {
    let object = data.as_object().ok_or(Error::Browser)?;
    if object
        .keys()
        .any(|name| !matches!(name.as_str(), "items" | "files" | "dragOperationsMask"))
        || object
            .get("files")
            .is_some_and(|files| files.as_array().is_none_or(|files| !files.is_empty()))
        || data["dragOperationsMask"]
            .as_i64()
            .is_none_or(|mask| !(-1..=65_535).contains(&mask))
    {
        return Err(Error::Denied);
    }
    let items = data["items"].as_array().ok_or(Error::Browser)?;
    if items.len() > MAX_ITEMS {
        return Err(Error::Limit);
    }
    let mut bytes = 0;
    for item in items {
        let fields = item.as_object().ok_or(Error::Browser)?;
        for (name, value) in fields {
            if !matches!(name.as_str(), "mimeType" | "data" | "title" | "baseURL") {
                return Err(Error::Denied);
            }
            bytes += value.as_str().ok_or(Error::Browser)?.len();
        }
        if fields.get("data").is_none() || fields.get("mimeType").is_none() {
            return Err(Error::Browser);
        }
        if bytes > MAX_DATA {
            return Err(Error::Limit);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct Point {
    pub x: i64,
    pub y: i64,
}

impl Point {
    pub(crate) fn from_value(value: &Value) -> Result<Self> {
        let coords = value
            .as_array()
            .filter(|coords| coords.len() == 2)
            .ok_or(Error::Stale)?;
        let coord = |index: usize| {
            coords[index]
                .as_i64()
                .filter(|n| (0..20_000).contains(n))
                .ok_or(Error::Stale)
        };
        Ok(Self {
            x: coord(0)?,
            y: coord(1)?,
        })
    }
}

struct Ready {
    context: i64,
    source: Point,
    target: Point,
}

#[derive(Default)]
struct Progress {
    input_sent: bool,
    pressed: bool,
    drop_sent: bool,
}

impl Chromium {
    /// Drag two published, explicitly marked regions in a scoped loopback document.
    pub fn drag_observed_with_guard(
        &mut self,
        source: &str,
        target: &str,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<()> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !self
            .active
            .as_ref()
            .is_some_and(|active| active.trusted_drag)
        {
            return Err(Error::Denied);
        }
        let proof = self.published_drag(source, target, until, cancel)?;
        let reply = self.command(
            "Page.createIsolatedWorld",
            json!({"frameId":self.frame,"worldName":WORLD}),
            until,
            cancel,
        )?;
        let context = reply["executionContextId"].as_i64().ok_or(Error::Stale)?;
        let mut progress = Progress::default();
        let ready = self.arm_drag(&proof, context, until, cancel);
        let action = match ready {
            Ok(ref ready) => self.drag_path(ready, &proof, until, cancel, can_apply, &mut progress),
            Err(error) => Err(error),
        };
        let cleanup = self.finish_drag(ready.ok(), context, &progress, action.is_ok());
        if cleanup.is_err() || (progress.drop_sent && action.is_err()) {
            self.close();
            return Err(Error::InteractionUncertain);
        }
        if progress.input_sent {
            self.semantic_refs.clear();
            self.pending_form = None;
            if action.is_err() {
                return Err(Error::InteractionInterrupted);
            }
        }
        action
    }

    fn arm_drag(
        &mut self,
        proof: &Proof,
        context: i64,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Ready> {
        let source = self.resolve_interaction_node(proof.source_node, context, until, cancel)?;
        let target = self.resolve_interaction_node(proof.target_node, context, until, cancel)?;
        let coordinates = guard_value(self.command("Runtime.callFunctionOn", json!({
            "objectId":source,
            "functionDeclaration":"function (target,url,sourceLabel,targetLabel) { return globalThis.adlTrustedDrag('arm', this, target, url, sourceLabel, targetLabel); }",
            "arguments":[{"objectId":target},{"value":proof.url},{"value":proof.source_label},{"value":proof.target_label}],
            "returnByValue":true, "silent":true,
        }), until, cancel)?)?;
        let source = Point::from_value(&coordinates["source"])?;
        let target = Point::from_value(&coordinates["target"])?;
        if (source.x - target.x).abs().max((source.y - target.y).abs()) < 12 {
            return Err(Error::Stale);
        }
        Ok(Ready {
            context,
            source,
            target,
        })
    }

    fn drag_path(
        &mut self,
        ready: &Ready,
        proof: &Proof,
        until: Instant,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
        progress: &mut Progress,
    ) -> Result<()> {
        authorized(until, cancel, can_apply)?;
        self.active
            .as_mut()
            .ok_or(Error::Browser)?
            .drag
            .set_armed(true);
        self.command(
            "Input.setInterceptDrags",
            json!({"enabled":true}),
            until,
            cancel,
        )?;
        self.drag_guard(ready.context, "hover", until, cancel)?;
        authorized(until, cancel, can_apply)?;
        self.active
            .as_mut()
            .ok_or(Error::Browser)?
            .block_resource_reads();
        progress.input_sent = true;
        self.command(
            "Input.dispatchMouseEvent",
            mouse_packet("hover", ready.source),
            until,
            cancel,
        )?;
        self.drag_guard(ready.context, "press", until, cancel)?;
        authorized(until, cancel, can_apply)?;
        progress.pressed = true;
        self.command(
            "Input.dispatchMouseEvent",
            mouse_packet("press", ready.source),
            until,
            cancel,
        )?;
        self.drag_guard(ready.context, "move", until, cancel)?;
        authorized(until, cancel, can_apply)?;
        self.command(
            "Input.dispatchMouseEvent",
            mouse_packet("move", ready.target),
            until,
            cancel,
        )?;
        let intercept_until = until.min(Instant::now() + Duration::from_millis(500));
        let payload = loop {
            let state = self.drag_guard(ready.context, "state", intercept_until, cancel)?;
            if let Some(data) = self.active.as_mut().ok_or(Error::Browser)?.drag.take() {
                if state["started"] != true {
                    return Err(Error::Stale);
                }
                break data;
            }
            authorized(intercept_until, cancel, can_apply)?;
            std::thread::sleep(Duration::from_millis(10));
        };
        for (stage, packet) in [("enter", "dragEnter"), ("over", "dragOver")] {
            self.drag_guard(ready.context, stage, until, cancel)?;
            authorized(until, cancel, can_apply)?;
            self.command(
                "Input.dispatchDragEvent",
                drag_packet(packet, ready.target, &payload),
                until,
                cancel,
            )?;
        }
        if self.drag_guard(ready.context, "state", until, cancel)?["accepted"] != true
            || self.live_dom_loader(&proof.url, until, cancel)? != proof.loader
        {
            return Err(Error::Stale);
        }
        self.drag_guard(ready.context, "drop", until, cancel)?;
        authorized(until, cancel, can_apply)?;
        progress.drop_sent = true;
        self.command(
            "Input.dispatchDragEvent",
            drag_packet("drop", ready.target, &payload),
            until,
            cancel,
        )?;
        let state = self.drag_guard(ready.context, "state", until, cancel)?;
        if state["dropped"] != true
            || state["ended"] != true
            || self.live_dom_loader(&proof.url, until, cancel)? != proof.loader
        {
            return Err(Error::InteractionUncertain);
        }
        Ok(())
    }

    fn finish_drag(
        &mut self,
        ready: Option<Ready>,
        context: i64,
        progress: &Progress,
        done: bool,
    ) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(750);
        let active = self.active.as_mut().ok_or(Error::Browser)?;
        let capturing = active.drag.armed;
        let intercepted = active.drag.was_intercepted();
        active.drag.set_armed(false);
        if let Some(ready) = ready.filter(|_| progress.pressed && !done) {
            if intercepted {
                self.command(
                    "Input.dispatchDragEvent",
                    drag_packet(
                        "dragCancel",
                        ready.target,
                        &json!({"items":[],"dragOperationsMask":65535}),
                    ),
                    until,
                    &CLEANUP,
                )?;
            } else if !progress.drop_sent {
                self.command("Input.cancelDragging", json!({}), until, &CLEANUP)?;
                self.command(
                    "Input.dispatchMouseEvent",
                    mouse_packet("release", ready.source),
                    until,
                    &CLEANUP,
                )?;
            }
        }
        if capturing {
            self.command(
                "Input.setInterceptDrags",
                json!({"enabled":false}),
                until,
                &CLEANUP,
            )?;
        }
        self.drag_guard(context, "finish", until, &CLEANUP)?;
        self.command(
            "Runtime.releaseObjectGroup",
            json!({"objectGroup":OBJECT_GROUP}),
            until,
            &CLEANUP,
        )?;
        Ok(())
    }

    fn drag_guard(
        &mut self,
        context: i64,
        step: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        guard_value(self.command(
            "Runtime.callFunctionOn",
            json!({
                "executionContextId":context,
                "functionDeclaration":"function (step) { return globalThis.adlTrustedDrag(step); }",
                "arguments":[{"value":step}], "returnByValue":true, "silent":true
            }),
            until,
            cancel,
        )?)
    }
}

pub(crate) fn authorized(
    until: Instant,
    cancel: &AtomicBool,
    can_apply: &impl Fn() -> bool,
) -> Result<()> {
    check(until, cancel)?;
    if !can_apply() {
        return Err(Error::Cancelled);
    }
    Ok(())
}

pub(crate) fn guard_value(reply: Value) -> Result<Value> {
    if reply.get("exceptionDetails").is_some() || reply["result"]["value"].is_null() {
        return Err(Error::Stale);
    }
    Ok(reply["result"]["value"].clone())
}

pub(crate) fn mouse_packet(event: &str, point: Point) -> Value {
    let (method, button, buttons) = match event {
        "hover" => ("mouseMoved", "none", 0),
        "press" => ("mousePressed", "left", 1),
        "move" => ("mouseMoved", "left", 1),
        "release" => ("mouseReleased", "left", 0),
        _ => unreachable!("fixed native drag phase"),
    };
    json!({"type":method,"x":point.x,"y":point.y,"button":button,"buttons":buttons,
        "clickCount":u8::from(matches!(event, "press" | "release"))})
}

pub(crate) fn drag_packet(event: &str, point: Point, data: &Value) -> Value {
    json!({"type":event,"x":point.x,"y":point.y,"modifiers":0,"data":data})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_interception_from_the_armed_browser_session_is_admitted() {
        let mut state = Interception::default();
        let data =
            json!({"dragOperationsMask":1,"items":[{"mimeType":"text/plain","data":"from page"}]});
        let make = |session| json!({"method":"Input.dragIntercepted","sessionId":session,"params":{"data":data}});
        state.record(&mut make("expected"), "expected").unwrap();
        assert!(!state.was_intercepted());
        state.set_armed(true);
        state.record(&mut make("other"), "expected").unwrap();
        assert!(!state.was_intercepted());
        state.record(&mut make("expected"), "expected").unwrap();
        assert_eq!(state.take().as_ref(), Some(&data));
        assert_eq!(
            state.record(&mut make("expected"), "expected"),
            Err(Error::Stale)
        );
        state.set_armed(false);
        assert!(!state.was_intercepted());
        assert!(state.take().is_none());
    }

    #[test]
    fn rejects_files_and_oversized_data_without_losing_cleanup_state() {
        let mut state = Interception::default();
        state.set_armed(true);
        let make = |data| json!({"sessionId":"browser","method":"Input.dragIntercepted","params":{"data":data}});
        let mut invalid =
            make(json!({"dragOperationsMask":1,"files":["outside-fixture"],"items":[]}));
        assert_eq!(state.record(&mut invalid, "browser"), Err(Error::Denied));
        assert!(state.was_intercepted());
        assert!(state.take().is_none());
        state.set_armed(true);
        let mut large = make(
            json!({"dragOperationsMask":1,"items":[{"mimeType":"text/plain","data":"a".repeat(MAX_DATA)}]}),
        );
        assert_eq!(state.record(&mut large, "browser"), Err(Error::Limit));
        assert!(state.was_intercepted());
        assert!(state.take().is_none());
    }
}
