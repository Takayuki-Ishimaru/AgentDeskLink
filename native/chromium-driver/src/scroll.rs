use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use adl_browser_runtime::dom_scroll::{Facts, Mode, PlanningError, plan_scroll};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Chromium, DriverError as Error, NO_CANCEL, OPERATION, Result, check, string};

pub use adl_browser_runtime::dom_scroll::Direction as ScrollDirection;

const OBJECT_GROUP: &str = "adl-page-scroll";
const PAGE_SCROLLER: &str = "Reflect.get(Document.prototype, 'scrollingElement', document)";
const SCROLL: &str = include_str!("scroll.js");
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ScrollReading {
    Ready { height: i32, extent: i32 },
    Limited,
    Stale,
    Applied { before: f64, after: f64 },
}

impl Chromium {
    /// Move the current scoped main document by one page step, reporting whether it moved.
    pub fn scroll_page_with_guard(
        &mut self,
        direction: ScrollDirection,
        cancel: &AtomicBool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<bool> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !self.active.as_ref().is_some_and(|active| active.javascript) {
            return Err(Error::Unsupported);
        }
        let url = self.current.as_ref().ok_or(Error::Browser)?.0.clone();
        let loader = self.scroll_loader(&url, until, cancel)?;
        let world = self.command(
            "Page.createIsolatedWorld",
            json!({"frameId":self.frame,"worldName":OBJECT_GROUP}),
            until,
            cancel,
        )?;
        let context = world["executionContextId"].as_i64().ok_or(Error::Stale)?;
        let outcome = self.scroll_page_in_world(
            &url,
            &loader,
            context,
            direction,
            (until, cancel),
            can_apply,
        );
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

    fn scroll_page_in_world(
        &mut self,
        url: &str,
        loader: &str,
        context: i64,
        direction: ScrollDirection,
        budget: (Instant, &AtomicBool),
        can_apply: &impl Fn() -> bool,
    ) -> Result<bool> {
        let (until, cancel) = budget;
        let reply = self.command(
            "Runtime.evaluate",
            json!({"expression":PAGE_SCROLLER,"contextId":context,"objectGroup":OBJECT_GROUP,"silent":true}),
            until,
            cancel,
        )?;
        if reply.get("exceptionDetails").is_some() {
            return Err(Error::Stale);
        }
        let object = &reply["result"];
        if object["subtype"] == "null" {
            return Err(Error::Unsupported);
        }
        let id = object["objectId"].as_str().ok_or(Error::Stale)?;
        let request = |plan| {
            json!({
                "functionDeclaration":SCROLL,"objectId":id,
                "arguments":[{"value":url},{"value":plan}],
                "returnByValue":true,"silent":true,
            })
        };
        let observed = self.command(
            "Runtime.callFunctionOn",
            request(Value::Null),
            until,
            cancel,
        )?;
        let (height, extent) = match scroll_reading(observed, Error::Stale)? {
            ScrollReading::Ready { height, extent } if height >= 0 && extent >= 0 => {
                (height, extent)
            }
            ScrollReading::Limited => return Err(Error::Limit),
            _ => return Err(Error::Stale),
        };
        let facts = Facts::page(f64::from(height), f64::from(extent));
        let plan = plan_scroll(Mode::Page, direction, &facts).map_err(|error| match error {
            PlanningError::Unscrollable => {
                crate::warnings::set_reason(crate::warnings::NOT_SCROLLABLE);
                Error::Unsupported
            }
            PlanningError::Limited => Error::Limit,
        })?;
        if self.scroll_loader(url, until, cancel)? != loader {
            return Err(Error::Stale);
        }
        check(until, cancel)?;
        if !can_apply() {
            return Err(Error::Cancelled);
        }
        check(until, cancel)?;
        let request = request(json!({"height":height,"extent":extent,"delta":plan.delta()}));
        // A scroll listener or newly visible content can initiate requests after dispatch.
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        let previous = active.replace_resource_read_block(true);
        let reply = self
            .command("Runtime.callFunctionOn", request, until, cancel)
            .map_err(|_| Error::InteractionUncertain)?;
        let moved = match scroll_reading(reply, Error::InteractionUncertain)? {
            ScrollReading::Stale => {
                self.active
                    .as_mut()
                    .ok_or(Error::InteractionUncertain)?
                    .replace_resource_read_block(previous);
                return Err(Error::Stale);
            }
            ScrollReading::Applied { before, after }
                if bounded_offset(before) && bounded_offset(after) =>
            {
                before != after
            }
            _ => return Err(Error::InteractionUncertain),
        };
        self.semantic_refs.clear();
        self.pending_form = None;
        if self
            .scroll_loader(url, until, cancel)
            .map_err(|_| Error::InteractionUncertain)?
            != loader
        {
            return Err(Error::InteractionUncertain);
        }
        Ok(moved)
    }

    fn scroll_loader(&mut self, url: &str, until: Instant, cancel: &AtomicBool) -> Result<String> {
        let tree = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        page_scroll_loader(&tree["frameTree"]["frame"], &self.frame, url).map(str::to_owned)
    }
}

fn page_scroll_loader<'frame>(frame: &'frame Value, id: &str, url: &str) -> Result<&'frame str> {
    // Scoped navigation strips fragments. CDP reports any subsequent fragment separately.
    if frame["id"].as_str() != Some(id)
        || frame["url"].as_str() != Some(url)
        || frame
            .get("urlFragment")
            .is_some_and(|value| value.as_str() != Some(""))
    {
        return Err(Error::Stale);
    }
    string(frame, "loaderId")
}

fn scroll_reading(mut reply: Value, error: Error) -> Result<ScrollReading> {
    if reply.get("exceptionDetails").is_some() {
        return Err(error);
    }
    serde_json::from_value(reply["result"]["value"].take()).map_err(|_| error)
}

fn bounded_offset(offset: f64) -> bool {
    offset.abs() <= f64::from(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_scroll_identity_includes_the_document_fragment() {
        let url = "https://example.test/document";
        let mut frame = json!({"id":"main","url":url,"loaderId":"initial"});
        assert_eq!(page_scroll_loader(&frame, "main", url), Ok("initial"));
        frame["urlFragment"] = json!("#changed");
        assert_eq!(page_scroll_loader(&frame, "main", url), Err(Error::Stale));
    }
}
