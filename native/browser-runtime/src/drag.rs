use crate::input::{MousePacket, MouseStep, Point, mouse_packet};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum State {
    Ready,
    Hovered { point: Point },
    Pressed { point: Point },
    Native { point: Point, drop_ready: bool },
    Finished,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Hover { point: Point },
    Press,
    Move { point: Point },
    EnterNative,
    PrepareFinish,
    Finish,
    Cancel { intercepted: bool },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Command {
    Mouse { packet: MousePacket },
    Native { packet: NativePacket },
    StopNative,
}

#[derive(Serialize)]
struct NativePacket {
    #[serde(rename = "type")]
    event: &'static str,
    #[serde(flatten)]
    point: Point,
    modifiers: u8,
}

#[derive(Serialize)]
pub struct Transition {
    state: State,
    commands: Vec<Command>,
}

pub fn step(state: State, event: Event) -> Option<Transition> {
    let mouse = |step, point| Command::Mouse {
        packet: mouse_packet(step, point),
    };
    let native = |event, point| Command::Native {
        packet: NativePacket {
            event,
            point,
            modifiers: 0,
        },
    };
    let (state, commands) = match (state, event) {
        (State::Ready, Event::Hover { point }) => (
            State::Hovered { point },
            vec![mouse(MouseStep::Hover, point)],
        ),
        (State::Hovered { point }, Event::Press) => (
            State::Pressed { point },
            vec![mouse(MouseStep::Press, point)],
        ),
        (State::Pressed { .. }, Event::Move { point }) => (
            State::Pressed { point },
            vec![mouse(MouseStep::Drag, point)],
        ),
        (State::Pressed { point }, Event::EnterNative) => (
            State::Native {
                point,
                drop_ready: false,
            },
            vec![native("dragEnter", point)],
        ),
        (State::Native { .. }, Event::Move { point }) => (
            State::Native {
                point,
                drop_ready: false,
            },
            vec![native("dragOver", point)],
        ),
        (
            State::Native {
                point,
                drop_ready: false,
            },
            Event::PrepareFinish,
        ) => (
            State::Native {
                point,
                drop_ready: true,
            },
            vec![native("dragOver", point)],
        ),
        (State::Pressed { .. }, Event::PrepareFinish) => (state, vec![]),
        (State::Pressed { point }, Event::Finish) => {
            (State::Finished, vec![mouse(MouseStep::Release, point)])
        }
        (
            State::Native {
                point,
                drop_ready: true,
            },
            Event::Finish,
        ) => (State::Finished, vec![native("drop", point)]),
        (State::Pressed { point }, Event::Cancel { intercepted: false }) => (
            State::Finished,
            vec![Command::StopNative, mouse(MouseStep::Release, point)],
        ),
        (State::Pressed { point }, Event::Cancel { intercepted: true })
        | (State::Native { point, .. }, Event::Cancel { .. }) => {
            (State::Finished, vec![native("dragCancel", point)])
        }
        (_, Event::Cancel { .. }) => (State::Finished, vec![]),
        _ => return None,
    };
    Some(Transition { state, commands })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn value(state: State, event: Event) -> Value {
        json!(step(state, event).unwrap().commands)
    }

    fn point() -> Point {
        serde_json::from_value(json!({"x": 12.0, "y": 15.0})).unwrap()
    }

    #[test]
    fn pressed_mouse_keeps_a_button_until_release() {
        let point = point();
        assert_eq!(
            value(State::Ready, Event::Hover { point })[0]["packet"]["buttons"],
            0
        );
        assert_eq!(
            value(State::Hovered { point }, Event::Press)[0]["packet"]["type"],
            "mousePressed"
        );
        assert_eq!(
            value(State::Pressed { point }, Event::Move { point })[0]["packet"]["buttons"],
            1
        );
        assert_eq!(
            value(State::Pressed { point }, Event::Finish)[0]["packet"]["type"],
            "mouseReleased"
        );
        let cleanup = value(
            State::Pressed { point },
            Event::Cancel { intercepted: false },
        );
        assert_eq!(cleanup[0]["kind"], "stop_native");
        assert_eq!(cleanup[1]["packet"]["type"], "mouseReleased");
    }

    #[test]
    fn intercepted_drag_commits_once_and_aborts_without_a_drop() {
        let point = point();
        assert_eq!(
            value(State::Pressed { point }, Event::EnterNative)[0]["packet"]["type"],
            "dragEnter"
        );
        let native = State::Native {
            point,
            drop_ready: false,
        };
        assert_eq!(
            value(native, Event::Move { point })[0]["packet"]["type"],
            "dragOver"
        );
        assert!(step(native, Event::Finish).is_none());
        let ready = step(native, Event::PrepareFinish).unwrap();
        assert_eq!(json!(ready.commands)[0]["packet"]["type"], "dragOver");
        let finished = step(ready.state, Event::Finish).unwrap();
        assert_eq!(json!(finished.commands)[0]["packet"]["type"], "drop");
        assert_eq!(
            value(finished.state, Event::Cancel { intercepted: true }),
            json!([])
        );
        for state in [State::Pressed { point }, native, ready.state] {
            assert_eq!(
                value(state, Event::Cancel { intercepted: true })[0]["packet"]["type"],
                "dragCancel"
            );
        }
        assert!(step(State::Finished, Event::Finish).is_none());
    }
}
