//! Identity of a same-origin nested document, for controls observed inside a frame.
//!
//! A control in a frame is acted on in an isolated world of that frame. Before and after the
//! dispatch the driver proves from the browser's own frame tree (never from page script) that the
//! frame is still the same document, that it is a descendant of the main frame, and that it has the
//! same security origin: a sandboxed or cross-origin frame can never be acted on through the
//! backend node ids of the DOM snapshot.

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::{Value, json};

use crate::dom_interaction::Proof;
use crate::semantics::FrameRef;
use crate::{Chromium, DriverError as Error, Result};

const MAX_FRAME_TREE_DEPTH: usize = 8;

fn find<'tree>(node: &'tree Value, id: &str, depth: usize) -> Option<&'tree Value> {
    if depth > MAX_FRAME_TREE_DEPTH {
        return None;
    }
    for child in node["childFrames"].as_array()? {
        if child["frame"]["id"].as_str() == Some(id) {
            return Some(&child["frame"]);
        }
        if let Some(found) = find(child, id, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// The loader of `frame`, when the frame tree still shows it as a same-origin descendant that holds
/// the document the control was observed in.
pub(crate) fn nested_loader(tree: &Value, main_frame: &str, frame: &FrameRef) -> Result<String> {
    let root = &tree["frameTree"];
    let main = &root["frame"];
    let origin = main["securityOrigin"].as_str().unwrap_or_default();
    if main["id"].as_str() != Some(main_frame) || !origin.starts_with("http") {
        return Err(Error::Stale);
    }
    let nested = find(root, &frame.id, 0).ok_or(Error::Stale)?;
    // Chromium reports the origin of an inline document (srcdoc, blank) as the empty tuple "://",
    // whether it inherited the page's origin or not. The observation refuses a frame element that
    // sandboxes it, and the page script refuses a frame it cannot reach through `frameElement`.
    let inline = matches!(frame.url.as_str(), "about:srcdoc" | "about:blank");
    let same_origin = nested["securityOrigin"].as_str() == Some(origin)
        || (inline && nested["securityOrigin"].as_str() == Some("://"));
    if nested["url"].as_str() != Some(frame.url.as_str())
        || nested.get("unreachableUrl").is_some()
        || !same_origin
    {
        return Err(Error::Stale);
    }
    nested["loaderId"]
        .as_str()
        .map(str::to_owned)
        .ok_or(Error::Stale)
}

impl Chromium {
    pub(crate) fn nested_frame_loader(
        &mut self,
        frame: &FrameRef,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let tree = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        nested_loader(&tree, &self.frame, frame)
    }

    /// The isolated world of the document that owns the control: a nested one when the control is
    /// inside a frame, otherwise the main document.
    pub(crate) fn proof_world(
        &mut self,
        proof: &Proof,
        name: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<i64> {
        let frame = proof.frame.as_ref().map_or(self.frame.as_str(), |frame| frame.id.as_str());
        let frame = frame.to_owned();
        let nested = proof.frame.is_some();
        let world = self
            .command(
                "Page.createIsolatedWorld",
                json!({"frameId":frame, "worldName":name}),
                until,
                cancel,
            )
            .map_err(|error| match error {
                // A nested document that is gone is a changed page.
                Error::Browser if nested => Error::Stale,
                error => error,
            })?;
        world["executionContextId"].as_i64().ok_or(Error::Stale)
    }

    /// Nothing in the nested document may have been replaced since the control was proved.
    pub(crate) fn check_frame_loader(
        &mut self,
        proof: &Proof,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let (Some(frame), Some(loader)) = (&proof.frame, &proof.frame_loader) else {
            return Ok(());
        };
        if self.nested_frame_loader(frame, until, cancel)? != *loader {
            return Err(Error::Stale);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(nested: Value) -> Value {
        json!({"frameTree":{"frame":{"id":"main","url":"http://127.0.0.1:1/","securityOrigin":"http://127.0.0.1:1","loaderId":"m"},
            "childFrames":[{"frame":{"id":"outer","url":"about:srcdoc","securityOrigin":"http://127.0.0.1:1","loaderId":"o"},
                "childFrames":[{"frame":nested}]}]}})
    }

    fn frame(id: &str) -> FrameRef {
        FrameRef { id: id.into(), url: "about:srcdoc".into() }
    }

    #[test]
    fn an_inline_frame_reports_the_empty_origin_but_a_served_one_must_match() {
        let inline = json!({"id":"inner","url":"about:srcdoc","securityOrigin":"://","loaderId":"i"});
        assert_eq!(nested_loader(&tree(inline), "main", &frame("inner")).as_deref(), Ok("i"));
        let served = json!({"id":"inner","url":"http://127.0.0.1:1/c","securityOrigin":"://","loaderId":"i"});
        let served_frame = FrameRef { id: "inner".into(), url: "http://127.0.0.1:1/c".into() };
        assert_eq!(nested_loader(&tree(served), "main", &served_frame), Err(Error::Stale));
    }

    #[test]
    fn a_nested_frame_is_proved_through_the_frame_tree_at_any_depth() {
        let nested = json!({"id":"inner","url":"about:srcdoc","securityOrigin":"http://127.0.0.1:1","loaderId":"i"});
        assert_eq!(nested_loader(&tree(nested.clone()), "main", &frame("inner")).as_deref(), Ok("i"));
        assert_eq!(nested_loader(&tree(nested.clone()), "main", &frame("outer")).as_deref(), Ok("o"));
        assert_eq!(nested_loader(&tree(nested.clone()), "main", &frame("missing")), Err(Error::Stale));
        assert_eq!(nested_loader(&tree(nested), "other", &frame("inner")), Err(Error::Stale));
    }

    #[test]
    fn an_opaque_navigated_or_unreachable_frame_is_never_proved() {
        let base = json!({"id":"inner","url":"about:srcdoc","securityOrigin":"http://127.0.0.1:1","loaderId":"i"});
        for (key, value) in [
            ("securityOrigin", json!("http://other.example")),
            ("url", json!("about:blank")),
            ("unreachableUrl", json!("http://127.0.0.1:1/x")),
        ] {
            let mut nested = base.clone();
            nested[key] = value;
            assert_eq!(nested_loader(&tree(nested), "main", &frame("inner")), Err(Error::Stale), "{key}");
        }
    }
}
