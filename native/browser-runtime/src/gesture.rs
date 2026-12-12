use serde::Deserialize;
use serde_json::{Map, Value, json};

const MIN_POINTS: usize = 2;
const MAX_POINTS: usize = 64;
const MAX_PATH_MS: f64 = 5000.0;
const EPSILON: f64 = 0.51;

#[derive(Clone, Copy)]
struct Failure {
    code: &'static str,
    reason: Option<&'static str>,
}

const INVALID: Failure = Failure {
    code: "E_INVALID_ARGUMENT",
    reason: None,
};
const DENIED: Failure = Failure {
    code: "E_POLICY_DENIED",
    reason: None,
};
const STALE: Failure = Failure {
    code: "E_STALE_STATE",
    reason: None,
};
const UNSUPPORTED: Failure = Failure {
    code: "E_UNSUPPORTED_ACTION",
    reason: None,
};
const INTERNAL: Failure = Failure {
    code: "E_INTERNAL",
    reason: None,
};

// Reasons are always constants from this module: untrusted text never reaches them.
fn fail(code: &'static str, reason: &'static str) -> Failure {
    Failure {
        code,
        reason: Some(reason),
    }
}

type Checked<T> = Result<T, Failure>;

fn outcome(result: Checked<Value>) -> Value {
    let mut out = Map::new();
    match result {
        Ok(payload) => {
            out.insert("ok".into(), json!(true));
            if let Value::Object(fields) = payload {
                out.extend(fields);
            }
        }
        Err(failure) => {
            out.insert("ok".into(), json!(false));
            out.insert("code".into(), json!(failure.code));
            if let Some(reason) = failure.reason {
                out.insert("reason".into(), json!(reason));
            }
        }
    }
    Value::Object(out)
}

fn num(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| value.is_finite())
}

// A JS property read on a non-object yields undefined, never a type error.
fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key)
}

fn number_in(value: &Value, key: &str, failure: Failure) -> Checked<f64> {
    field(value, key).and_then(num).ok_or(failure)
}

fn positive_in(value: &Value, key: &str, failure: Failure) -> Checked<f64> {
    let value = number_in(value, key, failure)?;
    (value > 0.0).then_some(value).ok_or(failure)
}

// Mirrors `===` for the JSON types a caller can place in these positions.
fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a == b,
        (Value::Number(_), Value::Number(_)) => match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        },
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Null, Value::Null) => true,
        _ => false,
    }
}

fn same_viewport(a: &Value, b: &Value) -> bool {
    [
        "width",
        "height",
        "scroll_x",
        "scroll_y",
        "device_scale_factor",
    ]
    .iter()
    .all(|key| match (field(a, key), field(b, key)) {
        (Some(a), Some(b)) => strict_eq(a, b),
        _ => false,
    })
}

fn valid_viewport(viewport: &Value) -> bool {
    viewport.is_object()
        && positive_in(viewport, "width", INVALID).is_ok()
        && positive_in(viewport, "height", INVALID).is_ok()
        && number_in(viewport, "scroll_x", INVALID).is_ok()
        && number_in(viewport, "scroll_y", INVALID).is_ok()
        && positive_in(viewport, "device_scale_factor", INVALID).is_ok()
}

fn inside_box(box_: &Value, points: &[Value]) -> bool {
    let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
        number_in(box_, "x", STALE),
        number_in(box_, "y", STALE),
        positive_in(box_, "width", STALE),
        positive_in(box_, "height", STALE),
    ) else {
        return false;
    };
    points.iter().all(|point| {
        let (Some(x_), Some(y_)) = (
            field(point, "x").and_then(num),
            field(point, "y").and_then(num),
        ) else {
            return false;
        };
        x_ >= x - EPSILON
            && x_ <= x + width + EPSILON
            && y_ >= y - EPSILON
            && y_ <= y + height + EPSILON
    })
}

pub fn validate(plan: &Value, policy: &Value, reference: &Value) -> Value {
    outcome(check_plan(plan, policy, reference))
}

fn check_plan(plan: &Value, policy: &Value, reference: &Value) -> Checked<Value> {
    if !policy.is_object() && !policy.is_array() {
        return Err(INVALID);
    }
    if policy.get("enabled") != Some(&Value::Bool(true)) {
        return Err(fail(DENIED.code, "gesture_disabled"));
    }
    let kind = field(plan, "kind").and_then(Value::as_str).unwrap_or("");
    if kind != "drag" && kind != "swipe" {
        return Err(INVALID);
    }
    let surfaces = policy
        .get("surfaces")
        .and_then(Value::as_array)
        .ok_or(INVALID)?;
    let surface_id = field(plan, "surface_id");
    let matches: Vec<&Value> = surfaces
        .iter()
        .filter(|surface| !surface.is_null() && (surface.is_object() || surface.is_array()))
        .filter(|surface| match (surface.get("id"), surface_id) {
            (Some(id), Some(wanted)) => strict_eq(id, wanted),
            (None, None) => true,
            _ => false,
        })
        .collect();
    if matches.len() != 1 {
        return Err(if matches.is_empty() {
            fail(DENIED.code, "gesture_surface_not_found")
        } else {
            DENIED
        });
    }
    let surface = matches[0];
    let kinds = surface
        .get("kinds")
        .and_then(Value::as_array)
        .ok_or(DENIED)?;
    if !kinds.iter().any(|allowed| allowed.as_str() == Some(kind)) {
        return Err(fail(DENIED.code, "gesture_kind_not_allowed"));
    }
    let selector = surface
        .get("selector")
        .and_then(Value::as_str)
        .filter(|selector| !selector.is_empty())
        .ok_or(INVALID)?;
    if field(reference, "coordinate_space").and_then(Value::as_str) != Some("viewport_css_pixels") {
        return Err(INVALID);
    }
    let viewport = field(reference, "viewport").ok_or(INVALID)?;
    if !valid_viewport(viewport) {
        return Err(INVALID);
    }
    let width = positive_in(viewport, "width", INVALID)?;
    let height = positive_in(viewport, "height", INVALID)?;
    let points = plan
        .get("points")
        .and_then(Value::as_array)
        .ok_or(INVALID)?;
    if points.len() < MIN_POINTS || points.len() > MAX_POINTS {
        return Err(INVALID);
    }
    let mut previous = f64::NEG_INFINITY;
    let mut first = (0.0, 0.0);
    let mut moved = false;
    let mut canonical = Vec::with_capacity(points.len());
    for (index, point) in points.iter().enumerate() {
        if !point.is_object() {
            return Err(INVALID);
        }
        let x = number_in(point, "x", INVALID)?;
        let y = number_in(point, "y", INVALID)?;
        let t_ms = number_in(point, "t_ms", INVALID)?;
        if !(0.0..=MAX_PATH_MS).contains(&t_ms) {
            return Err(INVALID);
        }
        if index == 0 {
            if t_ms != 0.0 {
                return Err(INVALID);
            }
            first = (x, y);
        } else {
            if t_ms <= previous {
                return Err(INVALID);
            }
            if x != first.0 || y != first.1 {
                moved = true;
            }
        }
        if x < 0.0 || x >= width || y < 0.0 || y >= height {
            return Err(INVALID);
        }
        previous = t_ms;
        // Copied out of the caller's value before any later step can observe a change.
        canonical.push(json!({ "x": x, "y": y, "t_ms": t_ms }));
    }
    if !moved {
        return Err(INVALID);
    }
    Ok(json!({
        "selector": selector,
        "kind": kind,
        "viewport": viewport,
        "points": canonical,
    }))
}

#[derive(Deserialize)]
pub struct LiveProbe {
    probe: Value,
    origin: Value,
    viewport: Value,
    points: Value,
    kind: Value,
    allow_all_operations: bool,
    require_box: bool,
    previous_box: Option<Value>,
}

pub fn probe(request: &LiveProbe) -> Value {
    outcome(check_probe(request))
}

fn check_probe(request: &LiveProbe) -> Checked<Value> {
    let LiveProbe {
        probe,
        origin,
        viewport,
        points,
        kind,
        allow_all_operations,
        require_box,
        previous_box,
    } = request;
    object_of(probe).ok_or(STALE)?;
    if !matches!(field(probe, "origin"), Some(Value::String(found)) if origin.as_str() == Some(found.as_str()))
    {
        return Err(STALE);
    }
    if !valid_viewport(viewport)
        || !field(probe, "viewport").is_some_and(|live| same_viewport(live, viewport))
    {
        return Err(STALE);
    }
    let box_ = field(probe, "box").ok_or(STALE)?;
    object_of(box_).ok_or(STALE)?;
    // A malformed live box is never proof, whatever the path looks like.
    number_in(box_, "x", STALE)?;
    number_in(box_, "y", STALE)?;
    positive_in(box_, "width", STALE)?;
    positive_in(box_, "height", STALE)?;
    let points = points.as_array().ok_or(INVALID)?;
    if !inside_box(box_, points) {
        return Err(DENIED);
    }
    if matches!(
        field(probe, "reason").and_then(Value::as_str),
        Some("blocked_target" | "occluded" | "outside")
    ) {
        return Err(DENIED);
    }
    if field(probe, "ok") != Some(&Value::Bool(true)) {
        return Err(DENIED);
    }
    if kind.as_str() == Some("swipe") && !*allow_all_operations {
        let action = field(probe, "touch_action")
            .and_then(Value::as_str)
            .ok_or(INTERNAL)?;
        if !action.trim().eq_ignore_ascii_case("none") {
            return Err(UNSUPPORTED);
        }
    }
    if *require_box {
        let previous_box = previous_box.as_ref().ok_or(STALE)?;
        object_of(previous_box).ok_or(STALE)?;
        for key in ["x", "y"] {
            if !matches!((field(box_, key), field(previous_box, key)), (Some(a), Some(b)) if strict_eq(a, b))
            {
                return Err(STALE);
            }
        }
        for key in ["width", "height"] {
            if positive_in(box_, key, STALE)? != positive_in(previous_box, key, STALE)? {
                return Err(STALE);
            }
        }
    }
    Ok(json!({ "box": box_ }))
}

fn object_of(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewport() -> Value {
        json!({"width": 200, "height": 100, "scroll_x": 0, "scroll_y": 8, "device_scale_factor": 1})
    }

    fn plan() -> Value {
        json!({"kind":"drag","surface_id":"surface","points":[
            {"x":10,"y":10,"t_ms":0,"extra":"discarded"},
            {"x":60,"y":20,"t_ms":5000}
        ]})
    }

    fn policy() -> Value {
        json!({"enabled":true,"surfaces":[{"id":"surface","selector":"#board","kinds":["drag"]}]})
    }

    fn reference() -> Value {
        json!({"coordinate_space":"viewport_css_pixels","viewport":viewport()})
    }

    #[test]
    fn concrete_surface_binding_and_exact_policy_errors() {
        let mut p = policy();
        let accepted = validate(&plan(), &p, &reference());
        assert_eq!(accepted["selector"], "#board");
        assert_eq!(accepted["points"][0].as_object().unwrap().len(), 3);
        p["surfaces"][0]["id"] = json!("different");
        assert_eq!(
            validate(&plan(), &p, &reference())["reason"],
            "gesture_surface_not_found"
        );
        let mut p = policy();
        p["surfaces"][0]["kinds"] = json!(["swipe"]);
        assert_eq!(
            validate(&plan(), &p, &reference())["reason"],
            "gesture_kind_not_allowed"
        );
        let mut p = policy();
        p["surfaces"]
            .as_array_mut()
            .unwrap()
            .push(policy()["surfaces"][0].clone());
        assert_eq!(
            validate(&plan(), &p, &reference()),
            json!({"ok": false, "code":"E_POLICY_DENIED"})
        );
        assert_eq!(
            validate(&Value::Null, &json!({"enabled":false}), &Value::Null)["reason"],
            "gesture_disabled"
        );
        assert_eq!(
            validate(&plan(), &Value::Null, &reference())["code"],
            "E_INVALID_ARGUMENT"
        );
    }

    #[test]
    fn path_rejects_repeated_time_no_movement_and_boundary_overflow() {
        for points in [
            json!([]),
            json!([{"x":10,"y":10,"t_ms":0}, {"x":80,"y":20,"t_ms":0}]),
            json!([{"x":10,"y":10,"t_ms":1}, {"x":80,"y":20,"t_ms":2}]),
            json!([{"x":10,"y":10,"t_ms":0}, {"x":10,"y":10,"t_ms":5}]),
            json!([{"x":10,"y":10,"t_ms":0}, {"x":200,"y":20,"t_ms":5}]),
            json!([{"x":10,"y":10,"t_ms":0}, {"x":80,"y":20,"t_ms":5001}]),
            json!(
                (0..65)
                    .map(|index| json!({"x": index, "y": 10,"t_ms": index}))
                    .collect::<Vec<_>>()
            ),
        ] {
            let mut p = plan();
            p["points"] = points;
            assert_eq!(
                validate(&p, &policy(), &reference())["code"],
                "E_INVALID_ARGUMENT"
            );
        }
        let mut r = reference();
        r["viewport"]["device_scale_factor"] = json!(0);
        assert_eq!(
            validate(&plan(), &policy(), &r)["code"],
            "E_INVALID_ARGUMENT"
        );
    }

    fn live_request() -> Value {
        json!({
            "probe": {
                "ok": true, "reason":"ok", "origin":"https://example.test", "viewport":viewport(),
                "box":{"x":10.5,"y":0,"width":70,"height":40}, "touch_action":" NONE "
            },
            "origin":"https://example.test", "viewport":viewport(), "points":plan()["points"],
            "kind":"swipe", "allow_all_operations":false, "require_box":false
        })
    }

    fn check_live(request: &Value) -> Value {
        probe(&serde_json::from_value(request.clone()).unwrap())
    }

    #[test]
    fn live_nested_viewport_box_and_touch_policy_are_checked() {
        let mut r = live_request();
        assert_eq!(check_live(&r)["ok"], true);
        r["probe"]["touch_action"] = json!("auto");
        assert_eq!(check_live(&r)["code"], "E_UNSUPPORTED_ACTION");
        r["allow_all_operations"] = json!(true);
        assert_eq!(check_live(&r)["ok"], true);
        r["probe"]["box"]["x"] = json!(10.52);
        assert_eq!(check_live(&r)["code"], "E_POLICY_DENIED");
        r["probe"]["viewport"]["scroll_y"] = json!(9);
        assert_eq!(check_live(&r)["code"], "E_STALE_STATE");
    }

    #[test]
    fn captured_and_live_proof_require_a_matching_box_without_masking_denial() {
        let mut r = live_request();
        r["require_box"] = json!(true);
        assert_eq!(check_live(&r)["code"], "E_STALE_STATE");
        r["previous_box"] = r["probe"]["box"].clone();
        assert_eq!(check_live(&r)["ok"], true);
        r["previous_box"]["width"] = json!(71);
        assert_eq!(check_live(&r)["code"], "E_STALE_STATE");
        r["probe"]["reason"] = json!("blocked_target");
        assert_eq!(check_live(&r)["code"], "E_POLICY_DENIED");
        r["probe"]["box"]["width"] = json!(0);
        assert_eq!(check_live(&r)["code"], "E_STALE_STATE");
    }
}
