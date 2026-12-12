//! `adl_act` click with a `point`: a control named by what is drawn at a viewport point.
//!
//! The point never reaches the page. The driver asks the browser which node is under it, ties that
//! node to an observed row through a fresh capture of the same document, and returns the row's
//! reference; the click then runs as an ordinary click of that element, so every permission,
//! approval, privacy, containment and held-write rule applies to it unchanged. A point on anything
//! that is not an observed control (an overlay, a protected region, a canvas, a frame that cannot be
//! observed) names nothing and the action is refused as stale.
//!
//! With a `frame_id` the point is in the pixels of a captured frame: the frame must be the newest
//! one of the session at the revision the session still has. Without one, `expected_revision`
//! alone ties the point to the observation it was read from.

use std::sync::atomic::AtomicBool;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Backend, DENIED, Engine, INVALID, Reply, STALE, UNSUPPORTED, act_extras,
    browser_gesture::FRAME_MAX_AGE, capture::visual_failure, decode, failure_detail,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    x: f64,
    y: f64,
    #[serde(default, deserialize_with = "super::non_null_optional")]
    frame_id: Option<String>,
}

impl Engine {
    pub(super) fn act_point(&self, args: Value, cancelled: &AtomicBool) -> Reply {
        let Value::Object(mut map) = args else {
            return Err(INVALID);
        };
        let point: Point = decode(map.remove("point").ok_or(INVALID)?)?;
        let session_id = map
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or(INVALID)?
            .to_owned();
        let revision = map.get("expected_revision").and_then(Value::as_u64).ok_or(INVALID)?;
        if map.get("action") != Some(&json!("click")) || map.contains_key("element_id") {
            return Err(INVALID);
        }
        if !point.x.is_finite() || !point.y.is_finite() || point.x < 0.0 || point.y < 0.0 {
            return Err(INVALID);
        }
        let (fields, extras) = act_extras::split(Value::Object(map))?;
        if !self.config.browser_dom_actions {
            return Err(DENIED);
        }
        let element_id = {
            let reference = self.session(&session_id)?;
            let mut session = self.lock(&reference, cancelled)?;
            if !matches!(session.backend, Backend::Browser { .. }) {
                return Err(UNSUPPORTED);
            }
            if revision != session.revision {
                return Err(failure_detail::stale_at(session.revision));
            }
            if let Some(frame_id) = &point.frame_id {
                // A frame is a claim about one revision of one session; an older, foreign or aged frame is refused.
                let frame = self
                    .visuals
                    .input_reference(&session_id, frame_id, FRAME_MAX_AGE)
                    .map_err(visual_failure)?;
                if frame.revision != revision
                    || session.revision != frame.revision
                    || session.target != frame.target_id
                {
                    return Err(STALE);
                }
                if point.x >= f64::from(frame.viewport.width) || point.y >= f64::from(frame.viewport.height) {
                    return Err(INVALID);
                }
            }
            let Backend::Browser { driver, .. } = &mut session.backend else {
                return Err(UNSUPPORTED);
            };
            let found = driver
                .observed_at_point(point.x, point.y, cancelled)
                .map_err(|error| self.browser_failure(error, cancelled))?;
            // The control must be one this session published to the caller.
            if !session.semantic_ids.contains(&found) {
                return Err(STALE);
            }
            found
        };
        let mut fields = fields;
        fields["element_id"] = json!(element_id);
        let action = self.normalize_click(decode(fields)?);
        self.act_extended(action, extras, cancelled, None)
    }
}
