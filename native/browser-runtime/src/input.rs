use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
pub struct Point {
    x: f64,
    y: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseIntent {
    Move,
    Click,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MousePacket {
    #[serde(rename = "type")]
    event: &'static str,
    #[serde(flatten)]
    point: Point,
    button: &'static str,
    buttons: u8,
    modifiers: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    click_count: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    force: Option<f32>,
}

pub enum MouseStep {
    Hover,
    Press,
    Drag,
    Release,
}

pub fn mouse_packet(step: MouseStep, point: Point) -> MousePacket {
    let (event, button, buttons, click_count, force) = match step {
        MouseStep::Hover => ("mouseMoved", "none", 0, None, Some(0.0)),
        MouseStep::Press => ("mousePressed", "left", 1, Some(1), Some(0.5)),
        MouseStep::Drag => ("mouseMoved", "left", 1, None, Some(0.5)),
        MouseStep::Release => ("mouseReleased", "left", 0, Some(1), None),
    };
    MousePacket {
        event,
        point,
        button,
        buttons,
        modifiers: 0,
        click_count,
        force,
    }
}

pub fn mouse(intent: MouseIntent, point: Point) -> Vec<MousePacket> {
    match intent {
        MouseIntent::Move => vec![mouse_packet(MouseStep::Hover, point)],
        // The caller moved and revalidated this exact point. Do not send a new hover between the proof and the press.
        MouseIntent::Click => vec![
            mouse_packet(MouseStep::Press, point),
            mouse_packet(MouseStep::Release, point),
        ],
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TouchPhase {
    Start,
    Move,
    End,
    Cancel,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TouchPacket {
    #[serde(rename = "type")]
    event: &'static str,
    touch_points: Vec<TouchPoint>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TouchPoint {
    #[serde(flatten)]
    point: Point,
    radius_x: u8,
    radius_y: u8,
    force: u8,
}

pub fn touch(phase: TouchPhase, point: Option<Point>) -> Option<TouchPacket> {
    let (event, touch_points) = match phase {
        TouchPhase::Start | TouchPhase::Move => (
            if matches!(phase, TouchPhase::Start) {
                "touchStart"
            } else {
                "touchMove"
            },
            vec![TouchPoint {
                point: point?,
                radius_x: 1,
                radius_y: 1,
                force: 1,
            }],
        ),
        TouchPhase::End => ("touchEnd", vec![]),
        TouchPhase::Cancel => ("touchCancel", vec![]),
    };
    Some(TouchPacket {
        event,
        touch_points,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mouse_preserves_fractional_chromium_coordinates_exactly() {
        let point: Point = serde_json::from_str(r#"{"x":28.274333882308138,"y":1}"#).unwrap();
        let encoded = serde_json::to_string(&mouse(MouseIntent::Move, point)).unwrap();
        let packet: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(
            packet[0]["x"].as_f64().unwrap().to_bits(),
            28.274333882308138_f64.to_bits(),
        );
    }

    #[test]
    fn verified_click_keeps_coordinates_and_releases_left_button_once() {
        let point = Point { x: 31.0, y: 29.0 };
        assert_eq!(
            json!(mouse(MouseIntent::Click, point)),
            json!([
                {"type":"mousePressed", "x":31.0, "y":29.0, "button":"left", "buttons":1, "modifiers":0, "clickCount":1, "force":0.5},
                {"type":"mouseReleased", "x":31.0, "y":29.0, "button":"left", "buttons":0, "modifiers":0, "clickCount":1},
            ])
        );
        assert_eq!(json!(mouse(MouseIntent::Move, point))[0]["buttons"], 0);
    }

    #[test]
    fn active_touch_needs_geometry_and_cancel_has_no_contact() {
        assert!(touch(TouchPhase::Start, None).is_none());
        let point = Point { x: 1.0, y: 2.0 };
        assert_eq!(
            json!(touch(TouchPhase::Move, Some(point))),
            json!({
                "type":"touchMove", "touchPoints": [{"x":1.0,"y":2.0,"radiusX":1,"radiusY":1,"force":1}]
            })
        );
        assert_eq!(
            json!(touch(TouchPhase::Cancel, Some(point))),
            json!({"type":"touchCancel", "touchPoints":[]})
        );
    }
}
