use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Retain,
    Measure,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct Box {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum State {
    Ready,
    Counting { mode: Mode },
    Element,
    Measure,
    Done,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Begin { mode: Mode, selector: String },
    Count { count: u64 },
    Element { handle: Option<u64> },
    Box { bounds: Option<Box> },
    Failed,
    Cancel { stale: Option<bool> },
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Command {
    Count { selector: String },
    ElementHandle,
    BoundingBox { timeout: u64 },
    Dispose { handle: u64 },
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Result {
    Element { handle: u64 },
    Box { bounds: Box },
    NoMatch,
    Failed,
    Stale,
    Cancelled,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Transition {
    state: State,
    commands: Vec<Command>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Result>,
}

const BOUNDING_BOX_TIMEOUT_MS: u64 = 1000;

fn usable(bounds: &Box) -> bool {
    bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
        && bounds.width > 0.0
        && bounds.height > 0.0
}

pub fn transition(state: State, event: Event) -> Option<Transition> {
    let step = |state, commands: Vec<Command>, result| {
        Some(Transition {
            state,
            commands,
            result,
        })
    };
    let no_match = |state| step(state, vec![], Some(Result::NoMatch));
    match (state, event) {
        (State::Ready, Event::Begin { mode, selector }) => step(
            State::Counting { mode },
            vec![Command::Count { selector }],
            None,
        ),
        (State::Counting { mode }, Event::Count { count }) => match count {
            1 if mode == Mode::Retain => step(State::Element, vec![Command::ElementHandle], None),
            1 => step(
                State::Measure,
                vec![Command::BoundingBox {
                    timeout: BOUNDING_BOX_TIMEOUT_MS,
                }],
                None,
            ),
            _ => no_match(State::Done),
        },
        (
            State::Element,
            Event::Element {
                handle: Some(handle),
            },
        ) => step(State::Done, vec![], Some(Result::Element { handle })),
        (State::Element, Event::Element { handle: None }) => no_match(State::Done),
        (
            State::Measure,
            Event::Box {
                bounds: Some(bounds),
            },
        ) if usable(&bounds) => step(State::Done, vec![], Some(Result::Box { bounds })),
        (State::Measure, Event::Box { .. }) => no_match(State::Done),
        // A handle resolved after the caller gave up must still be released.
        (
            State::Done,
            Event::Element {
                handle: Some(handle),
            },
        ) => step(State::Done, vec![Command::Dispose { handle }], None),
        (State::Counting { .. } | State::Element | State::Measure, Event::Failed) => {
            step(State::Done, vec![], Some(Result::Failed))
        }
        (State::Counting { .. } | State::Element | State::Measure, Event::Cancel { stale }) => {
            step(
                State::Done,
                vec![],
                Some(if stale.unwrap_or(false) {
                    Result::Stale
                } else {
                    Result::Cancelled
                }),
            )
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn run<S: Serialize + ?Sized>(state: &S, event: Value) -> Value {
        let state: State = serde_json::from_value(serde_json::to_value(state).unwrap()).unwrap();
        let event: Event = serde_json::from_value(event).unwrap();
        let transition = transition(state, event).unwrap();
        serde_json::to_value(transition).unwrap()
    }

    fn bounds(x: f64, y: f64, width: f64, height: f64) -> Value {
        json!({"x": x, "y": y, "width": width, "height": height})
    }

    #[test]
    fn retain_and_measure_drive_the_real_host_call_sequence() {
        let begin = run(
            &State::Ready,
            json!({"event": "begin", "mode": "retain", "selector": "#board >> internal:control=enter-frame"}),
        );
        assert_eq!(
            begin,
            json!({
                "state": {"phase": "counting", "mode": "retain"},
                "commands": [{"kind": "count", "selector": "#board >> internal:control=enter-frame"}]
            })
        );
        let handle = run(&begin["state"], json!({"event": "count", "count": 1}));
        assert_eq!(
            handle,
            json!({
                "state": {"phase": "element"},
                "commands": [{"kind": "element_handle"}]
            })
        );
        assert_eq!(
            run(&handle["state"], json!({"event": "element", "handle": 41})),
            json!({
                "state": {"phase": "done"},
                "commands": [],
                "result": {"kind": "element", "handle": 41}
            })
        );
        let begin = run(
            &State::Ready,
            json!({"event": "begin", "mode": "measure", "selector": "#board"}),
        );
        let box_call = run(&begin["state"], json!({"event": "count", "count": 1}));
        assert_eq!(
            box_call,
            json!({
                "state": {"phase": "measure"},
                "commands": [{"kind": "bounding_box", "timeout": 1000}]
            })
        );
        assert_eq!(
            run(
                &box_call["state"],
                json!({"event": "box", "bounds": bounds(4.0, 8.0, 120.0, 60.0)})
            ),
            json!({
                "state": {"phase": "done"},
                "commands": [],
                "result": {"kind": "box", "bounds": bounds(4.0, 8.0, 120.0, 60.0)}
            })
        );
    }

    #[test]
    fn missing_or_ambiguous_selectors_complete_with_no_match() {
        let counting = run(
            &State::Ready,
            json!({"event": "begin", "mode": "measure", "selector": "#x"}),
        )["state"]
            .clone();
        for count in [0_u64, 2, 7] {
            assert_eq!(
                run(&counting, json!({"event": "count", "count": count})),
                json!({"state": {"phase": "done"}, "commands": [], "result": {"kind": "no_match"}})
            );
        }
        assert_eq!(
            run(&State::Element, json!({"event": "element", "handle": null})),
            json!({"state": {"phase": "done"}, "commands": [], "result": {"kind": "no_match"}})
        );
        assert_eq!(
            run(&State::Measure, json!({"event": "box", "bounds": null})),
            json!({"state": {"phase": "done"}, "commands": [], "result": {"kind": "no_match"}})
        );
    }

    #[test]
    fn non_finite_or_non_positive_bounds_are_no_match() {
        // JSON cannot carry NaN/inf, so non-finite bounds are built directly.
        let bad_bounds = [
            Box {
                x: f64::NAN,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            Box {
                x: 0.0,
                y: f64::INFINITY,
                width: 10.0,
                height: 10.0,
            },
            Box {
                x: 0.0,
                y: 0.0,
                width: f64::NAN,
                height: 10.0,
            },
            Box {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: f64::INFINITY,
            },
        ];
        for bounds in bad_bounds {
            assert!(
                matches!(
                    transition(
                        State::Measure,
                        Event::Box {
                            bounds: Some(bounds)
                        }
                    )
                    .unwrap()
                    .result,
                    Some(Result::NoMatch)
                ),
                "{bounds:?}"
            );
        }
        for bad in [
            bounds(0.0, 0.0, 0.0, 10.0),
            bounds(0.0, 0.0, 10.0, 0.0),
            bounds(0.0, 0.0, -4.0, 10.0),
            bounds(0.0, 0.0, 10.0, -0.5),
        ] {
            assert_eq!(
                run(&State::Measure, json!({"event": "box", "bounds": bad}))["result"],
                json!({"kind": "no_match"})
            );
        }
        assert_eq!(
            run(
                &State::Measure,
                json!({"event": "box", "bounds": bounds(-2.5, -3.5, 0.25, 1e300)})
            )["result"]["kind"],
            json!("box")
        );
    }

    #[test]
    fn cancel_or_failure_then_a_late_element_disposes_exactly_once() {
        let element = run(
            &State::Ready,
            json!({"event": "begin", "mode": "retain", "selector": "#a"}),
        )["state"]
            .clone();
        let element = run(&element, json!({"event": "count", "count": 1}))["state"].clone();
        let cancelled = run(&element, json!({"event": "cancel"}));
        assert_eq!(cancelled["result"], json!({"kind": "cancelled"}));
        let done = cancelled["state"].clone();
        assert_eq!(
            run(&done, json!({"event": "element", "handle": 77})),
            json!({"state": {"phase": "done"}, "commands": [{"kind": "dispose", "handle": 77}]})
        );
        assert_eq!(
            run(&done, json!({"event": "element", "handle": 77})),
            json!({"state": {"phase": "done"}, "commands": [{"kind": "dispose", "handle": 77}]})
        );
        assert_eq!(
            run(&element, json!({"event": "cancel", "stale": true})),
            json!({"state": {"phase": "done"}, "commands": [], "result": {"kind": "stale"}})
        );
        let failed = run(&State::Measure, json!({"event": "failed"}));
        assert_eq!(failed["result"], json!({"kind": "failed"}));
        assert_eq!(
            run(&failed["state"], json!({"event": "element", "handle": 5})),
            json!({"state": {"phase": "done"}, "commands": [{"kind": "dispose", "handle": 5}]})
        );
    }

    #[test]
    fn done_ignores_stale_notifications_and_wrong_phase_events() {
        let done = State::Done;
        for event in [
            json!({"event": "count", "count": 1}),
            json!({"event": "box", "bounds": bounds(0.0, 0.0, 4.0, 4.0)}),
            json!({"event": "failed"}),
            json!({"event": "cancel"}),
            json!({"event": "element", "handle": null}),
            json!({"event": "begin", "mode": "retain", "selector": "#a"}),
        ] {
            let event: Event = serde_json::from_value(event).unwrap();
            assert!(transition(done, event).is_none());
        }
        for (state, event) in [
            (State::Ready, json!({"event": "count", "count": 1})),
            (State::Element, json!({"event": "box", "bounds": null})),
            (State::Measure, json!({"event": "element", "handle": 3})),
            (
                State::Counting { mode: Mode::Retain },
                json!({"event": "begin", "mode": "measure", "selector": "#b"}),
            ),
        ] {
            let event: Event = serde_json::from_value(event).unwrap();
            assert!(transition(state, event).is_none());
        }
    }

    #[test]
    fn each_scope_runs_its_own_state_machine_independently() {
        let scopes = [
            ("#left", "retain", json!({"event": "element", "handle": 11})),
            (
                "#right",
                "measure",
                json!({"event": "box", "bounds": bounds(1.0, 2.0, 3.0, 4.0)}),
            ),
        ];
        let mut states = Vec::new();
        for (selector, mode, final_event) in scopes {
            let begin = run(
                &State::Ready,
                json!({"event": "begin", "mode": mode, "selector": selector}),
            );
            assert_eq!(
                begin["commands"][0],
                json!({"kind": "count", "selector": selector})
            );
            let counting =
                run(&begin["state"], json!({"event": "count", "count": 1}))["state"].clone();
            states.push((counting, final_event));
        }
        let (left, left_final) = &states[0];
        let (right, right_final) = &states[1];
        assert_eq!(left["phase"], json!("element"));
        assert_eq!(right["phase"], json!("measure"));
        assert_eq!(
            run(left, left_final.clone())["result"],
            json!({"kind": "element", "handle": 11})
        );
        assert_eq!(
            run(right, right_final.clone())["result"],
            json!({"kind": "box", "bounds": bounds(1.0, 2.0, 3.0, 4.0)})
        );
    }
}
