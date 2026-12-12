use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::visual_store::Crop;
pub(crate) use adl_engine_core::input_proofs::Action as InputAction;

const MAX_SURFACES: usize = 16;
const MAX_FRAME_SIDE: u32 = 4096;
pub(crate) const MAX_PREPARE_TTL_MS: u64 = 30_000;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GestureKind {
    Drag,
    Swipe,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GestureBackend {
    MouseDrag,
    TouchSwipe,
    ScrollSwipe,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SwipeBackend {
    Scroll,
    Touch,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GestureSurface {
    pub(crate) id: String,
    pub(crate) region: Crop,
    pub(crate) kinds: Vec<GestureKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) swipe_backend: Option<SwipeBackend>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputPolicy {
    pub(crate) enabled: bool,
    pub(crate) surfaces: Vec<GestureSurface>,
}

impl InputPolicy {
    /// The policy of the `allowPhysicalInput` workspace grant: drags and
    /// swipes anywhere in a captured window of a granted application.
    pub(crate) fn whole_window() -> Self {
        Self {
            enabled: true,
            surfaces: vec![GestureSurface {
                id: "desktop".to_owned(),
                region: Crop {
                    x: 0,
                    y: 0,
                    width: MAX_FRAME_SIDE,
                    height: MAX_FRAME_SIDE,
                },
                kinds: vec![GestureKind::Drag, GestureKind::Swipe],
                swipe_backend: None,
            }],
        }
    }

    pub(crate) fn helper_json(&self) -> serde_json::Result<String> {
        let mut policy = self.clone();
        for surface in &mut policy.surfaces {
            if surface.kinds.contains(&GestureKind::Swipe) && surface.swipe_backend.is_none() {
                surface.swipe_backend = Some(SwipeBackend::Scroll);
            }
        }
        serde_json::to_string(&policy)
    }

    pub(crate) fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        self.surfaces.len() <= MAX_SURFACES
            && self.surfaces.iter().all(|surface| {
                let Crop {
                    x,
                    y,
                    width,
                    height,
                } = surface.region;
                let kinds: BTreeSet<_> = surface.kinds.iter().copied().collect();
                handle(&surface.id, 100)
                    && ids.insert(&surface.id)
                    && width > 0
                    && height > 0
                    && x.checked_add(width)
                        .is_some_and(|end| end <= MAX_FRAME_SIDE)
                    && y.checked_add(height)
                        .is_some_and(|end| end <= MAX_FRAME_SIDE)
                    && !kinds.is_empty()
                    && kinds.len() == surface.kinds.len()
                    && (surface.swipe_backend.is_none() || kinds.contains(&GestureKind::Swipe))
            })
    }

    pub(crate) fn gesture_backend(
        &self,
        request: &GestureRequest,
        backends: &[GestureBackend],
        width: u32,
        height: u32,
    ) -> Result<GestureBackend, &'static str> {
        if !self.enabled || !request.valid() {
            return Err("E_INVALID_ARGUMENT");
        }
        let surface = self
            .surfaces
            .iter()
            .find(|surface| {
                surface.id == request.surface_id && surface.kinds.contains(&request.kind)
            })
            .ok_or("E_APPROVAL_REQUIRED")?;
        let allowed_swipe = surface.swipe_backend.unwrap_or(SwipeBackend::Scroll);
        let backend = match (request.kind, request.swipe_backend) {
            (GestureKind::Drag, None) => GestureBackend::MouseDrag,
            (GestureKind::Swipe, choice) if choice.is_none_or(|value| value == allowed_swipe) => {
                match allowed_swipe {
                    SwipeBackend::Scroll => GestureBackend::ScrollSwipe,
                    SwipeBackend::Touch => GestureBackend::TouchSwipe,
                }
            }
            _ => return Err("E_UNSUPPORTED_ACTION"),
        };
        if !backends.contains(&backend) {
            return Err("E_UNSUPPORTED_ACTION");
        }
        let Crop {
            x,
            y,
            width: w,
            height: h,
        } = surface.region;
        if request.points.iter().any(|point| {
            !point.position().within(width, height)
                || point.x < f64::from(x)
                || point.x >= f64::from(x.saturating_add(w))
                || point.y < f64::from(y)
                || point.y >= f64::from(y.saturating_add(h))
        }) {
            return Err("E_POLICY_DENIED");
        }
        Ok(backend)
    }
}

pub(crate) fn payload_valid(action: InputAction, value: Option<&str>) -> bool {
    match (action, value) {
        (InputAction::Click, None) => true,
        (InputAction::Fill, Some(value)) => {
            value.len() <= 4096
                && !value.chars().any(|character| {
                    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
                })
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputPoint {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

impl InputPoint {
    pub(crate) fn valid(self) -> bool {
        (0.0..=f64::from(MAX_FRAME_SIDE)).contains(&self.x)
            && (0.0..=f64::from(MAX_FRAME_SIDE)).contains(&self.y)
    }

    pub(crate) fn within(self, width: u32, height: u32) -> bool {
        self.x >= 0.0 && self.x < f64::from(width) && self.y >= 0.0 && self.y < f64::from(height)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GestureRequest {
    pub(crate) session_id: String,
    pub(crate) frame_id: String,
    pub(crate) expected_revision: u64,
    pub(crate) surface_id: String,
    pub(crate) kind: GestureKind,
    #[serde(default, deserialize_with = "present_swipe")]
    pub(crate) swipe_backend: Option<SwipeBackend>,
    pub(crate) points: Vec<GesturePoint>,
}

impl GestureRequest {
    pub(crate) fn valid(&self) -> bool {
        handle(&self.surface_id, 100)
            && handle(&self.frame_id, 100)
            && (1..=9_007_199_254_740_991).contains(&self.expected_revision)
            && (2..=64).contains(&self.points.len())
            && self.points[0].t_ms == 0
            && self
                .points
                .iter()
                .all(|point| point.t_ms <= 5000 && point.position().valid())
            && self
                .points
                .windows(2)
                .all(|pair| pair[0].t_ms < pair[1].t_ms)
            && self
                .points
                .iter()
                .skip(1)
                .any(|point| point.position() != self.points[0].position())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GesturePoint {
    x: f64,
    y: f64,
    t_ms: u32,
}

impl GesturePoint {
    pub(crate) fn position(&self) -> InputPoint {
        InputPoint {
            x: self.x,
            y: self.y,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutedGesture {
    released_input: bool,
    verified: String,
    kind: GestureKind,
    points_executed: usize,
    #[serde(rename(serialize = "input_backend", deserialize = "backend"))]
    backend: GestureBackend,
}

impl ExecutedGesture {
    pub(crate) fn valid(&self, request: &GestureRequest, backend: GestureBackend) -> bool {
        self.released_input
            && self.verified == "input_sequence_completed"
            && self.kind == request.kind
            && self.points_executed == request.points.len()
            && self.backend == backend
    }
}

impl GestureBackend {
    pub(crate) fn swipe(self) -> Option<SwipeBackend> {
        match self {
            Self::MouseDrag => None,
            Self::TouchSwipe => Some(SwipeBackend::Touch),
            Self::ScrollSwipe => Some(SwipeBackend::Scroll),
        }
    }
}

fn present_swipe<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<SwipeBackend>, D::Error> {
    SwipeBackend::deserialize(input).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpectedTarget {
    #[serde(
        default,
        deserialize_with = "present_string",
        skip_serializing_if = "Option::is_none"
    )]
    role: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_string",
        skip_serializing_if = "Option::is_none"
    )]
    name: Option<String>,
}

impl ExpectedTarget {
    pub(crate) fn valid(&self) -> bool {
        (self.role.is_some() || self.name.is_some())
            && self
                .role
                .as_deref()
                .is_none_or(|role| text(role, 100, false))
            && self
                .name
                .as_deref()
                .is_none_or(|name| text(name, 512, false))
    }

    fn matches(&self, target: &PreparedTarget) -> bool {
        self.role.as_ref().is_none_or(|role| *role == target.role)
            && self.name.as_ref().is_none_or(|name| *name == target.name)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    start: u64,
    length: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparedTarget {
    pub(crate) role: String,
    pub(crate) name: String,
    enabled: bool,
    focused: bool,
    editable: bool,
    #[serde(
        default,
        deserialize_with = "present_selection",
        skip_serializing_if = "Option::is_none"
    )]
    selection: Option<Selection>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparedInput {
    #[serde(skip_serializing)]
    pub(crate) confirmation_id: String,
    pub(crate) expires_in_ms: u64,
    pub(crate) action: InputAction,
    pub(crate) target: PreparedTarget,
    pointer_on_target: bool,
    focus_matches_target: bool,
}

impl PreparedInput {
    pub(crate) fn validate(
        &mut self,
        action: InputAction,
        expected: Option<&ExpectedTarget>,
        windows: bool,
    ) -> bool {
        self.target.role.make_ascii_lowercase();
        if windows {
            self.target.role = match self.target.role.as_str() {
                "edit" => "textbox",
                "listitem" => "option",
                "radiobutton" => "radio",
                "hyperlink" => "link",
                "tabitem" => "tab",
                role => role,
            }
            .to_owned();
        }
        self.action == action
            && handle(&self.confirmation_id, 128)
            && (1..=MAX_PREPARE_TTL_MS).contains(&self.expires_in_ms)
            && self.pointer_on_target
            && self.target.enabled
            && (action != InputAction::Fill || self.target.editable)
            && self.target.focused == self.focus_matches_target
            && text(&self.target.role, 100, false)
            && text(&self.target.name, 512, true)
            && self.target.selection.as_ref().is_none_or(|selection| {
                selection.start <= 9_007_199_254_740_991
                    && selection.length <= 9_007_199_254_740_991
            })
            && expected.is_none_or(|want| want.matches(&self.target))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExecutedInput {
    released_input: bool,
    verified: String,
    action: InputAction,
}

impl ExecutedInput {
    pub(crate) fn valid(&self, action: InputAction) -> bool {
        self.released_input && self.verified == "input_sequence_completed" && self.action == action
    }
}

pub(crate) fn handle(value: &str, max: usize) -> bool {
    text(value, max, false) && !value.chars().any(char::is_control)
}

fn text(value: &str, max: usize, allow_empty: bool) -> bool {
    (allow_empty || !value.is_empty())
        && value.encode_utf16().count() <= max
        && !value.contains('\0')
}

fn present_string<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

fn present_selection<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Selection>, D::Error> {
    Selection::deserialize(input).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn configured_gesture_requires_exact_kind_backend_path_and_monotonic_time() {
        let policy: InputPolicy = serde_json::from_value(json!({"enabled":true,"surfaces":[{
            "id":"canvas","region":{"x":10,"y":20,"width":50,"height":60},"kinds":["drag","swipe"]
        }]}))
        .unwrap();
        assert!(policy.valid());
        let command: serde_json::Value =
            serde_json::from_str(&policy.helper_json().unwrap()).unwrap();
        assert_eq!(command["surfaces"][0]["swipe_backend"], "scroll");
        let input = json!({"session_id":"session","frame_id":"frame","expected_revision":1,
            "surface_id":"canvas","kind":"swipe","points":[{"x":10,"y":20,"t_ms":0},{"x":59,"y":79,"t_ms":30}]});
        let backends = [GestureBackend::ScrollSwipe, GestureBackend::MouseDrag];
        let plan = |value| {
            let request = serde_json::from_value(value).unwrap();
            policy.gesture_backend(&request, &backends, 100, 100)
        };
        assert_eq!(plan(input.clone()), Ok(GestureBackend::ScrollSwipe));
        let mut next = input.clone();
        next["points"][1]["x"] = json!(60);
        assert_eq!(plan(next), Err("E_POLICY_DENIED"));
        let mut next = input.clone();
        next["points"][1]["t_ms"] = json!(0);
        assert_eq!(plan(next), Err("E_INVALID_ARGUMENT"));
        let mut next = input.clone();
        next["surface_id"] = json!("other");
        assert_eq!(plan(next), Err("E_APPROVAL_REQUIRED"));
        let mut next = input.clone();
        next["swipe_backend"] = json!("touch");
        assert_eq!(plan(next), Err("E_UNSUPPORTED_ACTION"));
        let mut next = input;
        next["kind"] = json!("drag");
        assert_eq!(plan(next), Ok(GestureBackend::MouseDrag));
    }

    #[test]
    fn native_preparation_receipt_transports_no_native_confirmation() {
        let mut prepared: PreparedInput = serde_json::from_value(json!({
            "confirmation_id":"native-private", "expires_in_ms":1234, "action":"fill",
            "target":{"role":"edit","name":"Search","enabled":true,"focused":true,"editable":true},
            "pointer_on_target":true, "focus_matches_target":true
        }))
        .unwrap();
        assert!(prepared.validate(InputAction::Fill, None, true));
        let public = serde_json::to_value(&prepared).unwrap();
        assert_eq!(public["target"]["role"], "textbox");
        assert!(public.get("confirmation_id").is_none());
        assert!(!payload_valid(InputAction::Click, Some("text")));
        assert!(!payload_valid(
            InputAction::Fill,
            Some("line\u{2028}separator")
        ));
        assert!(payload_valid(InputAction::Fill, Some("テキスト")));
    }
}
