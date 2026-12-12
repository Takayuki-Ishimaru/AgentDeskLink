use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Page,
    Region,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Up,
    Down,
}

// The renderer ships only dimensions and the native computed overflow value.
#[derive(Deserialize)]
pub struct Candidate(f64, f64, String);

#[derive(Serialize)]
pub struct Plan {
    // None refers to the source document's scrolling element.
    index: Option<usize>,
    height: f64,
    delta: f64,
}

impl Plan {
    pub fn delta(&self) -> f64 {
        self.delta
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum State {
    Ready,
    Acquiring { mode: Mode, direction: Direction },
    Reading { mode: Mode, direction: Direction },
    Applying,
    Done,
}

#[derive(Deserialize)]
pub struct Facts {
    candidates: Vec<Candidate>,
    document: Option<(f64, f64)>,
    limited: bool,
}

impl Facts {
    pub fn page(height: f64, extent: f64) -> Self {
        Self {
            candidates: Vec::new(),
            document: Some((height, extent)),
            limited: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanningError {
    Unscrollable,
    Limited,
}

pub fn plan_scroll(
    mode: Mode,
    direction: Direction,
    facts: &Facts,
) -> std::result::Result<Plan, PlanningError> {
    if facts.limited {
        return Err(PlanningError::Limited);
    }
    plan(mode, direction, &facts.candidates, facts.document).ok_or(PlanningError::Unscrollable)
}

#[derive(Deserialize)]
pub struct Motion {
    before: f64,
    after: f64,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Begin { mode: Mode, direction: Direction },
    Acquired,
    Read { facts: Option<Facts> },
    Applied { motion: Option<Motion> },
    Failed,
    Cancel,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Command {
    Acquire { mode: Mode },
    Read,
    Mutate { plan: Plan },
    Dispose,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Result {
    Motion { moved: bool },
    Stale,
    Unscrollable,
    Limited,
    Cancelled,
    Failed,
}

#[derive(Serialize)]
pub struct Transition {
    state: State,
    command: Option<Command>,
    result: Option<Result>,
}

fn issue(state: State, command: Command) -> Transition {
    Transition {
        state,
        command: Some(command),
        result: None,
    }
}

fn finish(state: State, result: Result) -> Transition {
    Transition {
        state: State::Done,
        command: matches!(state, State::Reading { .. } | State::Applying)
            .then_some(Command::Dispose),
        result: Some(result),
    }
}

pub fn transition(state: State, event: Event) -> Option<Transition> {
    let next = match (state, event) {
        (State::Ready, Event::Begin { mode, direction }) => issue(
            State::Acquiring { mode, direction },
            Command::Acquire { mode },
        ),
        (State::Acquiring { mode, direction }, Event::Acquired) => {
            issue(State::Reading { mode, direction }, Command::Read)
        }
        (State::Reading { .. }, Event::Read { facts: None }) => finish(state, Result::Stale),
        (State::Reading { mode, direction }, Event::Read { facts: Some(facts) }) => {
            match plan_scroll(mode, direction, &facts) {
                Ok(plan) => issue(State::Applying, Command::Mutate { plan }),
                Err(PlanningError::Unscrollable) => finish(state, Result::Unscrollable),
                Err(PlanningError::Limited) => finish(state, Result::Limited),
            }
        }
        (State::Applying, Event::Applied { motion }) => finish(
            state,
            match motion {
                Some(Motion { before, after }) => Result::Motion {
                    moved: before != after,
                },
                None => Result::Stale,
            },
        ),
        (
            State::Ready | State::Acquiring { .. } | State::Reading { .. } | State::Applying,
            Event::Failed,
        ) => finish(state, Result::Failed),
        (
            State::Ready | State::Acquiring { .. } | State::Reading { .. } | State::Applying,
            Event::Cancel,
        ) => finish(state, Result::Cancelled),
        _ => return None,
    };
    Some(next)
}

fn plan(
    mode: Mode,
    direction: Direction,
    candidates: &[Candidate],
    document: Option<(f64, f64)>,
) -> Option<Plan> {
    let region = matches!(mode, Mode::Region);
    let target = region
        .then(|| {
            candidates
                .iter()
                .enumerate()
                .find_map(|(index, candidate)| {
                    let Candidate(height, extent, overflow) = candidate;
                    let scrollable = *height > 0.0
                        && *extent > *height
                        && ["auto", "scroll", "overlay"]
                            .iter()
                            .any(|value| overflow.contains(value));
                    scrollable.then_some((Some(index), *height))
                })
        })
        .flatten();
    let (index, height) = target.or_else(|| {
        let (height, extent) = document?;
        ((region || height > 0.0) && extent > height).then_some((None, height))
    })?;
    let sign = match direction {
        Direction::Up => -1.0,
        Direction::Down => 1.0,
    };
    Some(Plan {
        index,
        height,
        delta: sign * (height * 0.8).max(1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn effects_acquire_read_mutate_and_release_before_reporting_movement() {
        let begin = transition(
            State::Ready,
            Event::Begin {
                mode: Mode::Page,
                direction: Direction::Down,
            },
        )
        .unwrap();
        assert_eq!(
            json!(begin.command),
            json!({"kind":"acquire","mode":"page"})
        );
        let acquired = transition(begin.state, Event::Acquired).unwrap();
        assert_eq!(json!(acquired.command), json!({"kind":"read"}));
        let ready = transition(
            acquired.state,
            Event::Read {
                facts: Some(Facts {
                    candidates: vec![],
                    document: Some((100.0, 200.0)),
                    limited: false,
                }),
            },
        )
        .unwrap();
        assert_eq!(json!(ready.command)["kind"], "mutate");
        let motion = transition(
            ready.state,
            Event::Applied {
                motion: Some(Motion {
                    before: 0.0,
                    after: 80.0,
                }),
            },
        )
        .unwrap();
        assert_eq!(json!(motion.command), json!({"kind":"dispose"}));
        assert_eq!(json!(motion.result), json!({"kind":"motion","moved":true}));
        assert!(transition(motion.state, Event::Cancel).is_none());
    }

    #[test]
    fn unsupported_stale_and_cancelled_scrolling_dispose_without_a_mutation() {
        let reading = State::Reading {
            mode: Mode::Region,
            direction: Direction::Up,
        };
        for (event, result) in [
            (Event::Read { facts: None }, "stale"),
            (
                Event::Read {
                    facts: Some(Facts {
                        candidates: vec![],
                        document: None,
                        limited: false,
                    }),
                },
                "unscrollable",
            ),
            (
                Event::Read {
                    facts: Some(Facts {
                        candidates: vec![],
                        document: None,
                        limited: true,
                    }),
                },
                "limited",
            ),
            (Event::Cancel, "cancelled"),
        ] {
            let step = transition(reading, event).unwrap();
            assert_eq!(json!(step.command), json!({"kind":"dispose"}));
            assert_eq!(json!(step.result)["kind"], result);
        }
        assert!(
            transition(
                State::Acquiring {
                    mode: Mode::Page,
                    direction: Direction::Up
                },
                Event::Cancel
            )
            .unwrap()
            .command
            .is_none()
        );
    }

    #[test]
    fn nearest_live_scrollable_ancestor_wins_before_document() {
        let plan = plan(
            Mode::Region,
            Direction::Down,
            &[
                Candidate(60.0, 460.0, "hidden".into()),
                Candidate(0.0, 300.0, "scroll".into()),
                Candidate(180.0, 900.0, "auto".into()),
                Candidate(800.0, 2000.0, "scroll".into()),
            ],
            Some((1000.0, 3000.0)),
        )
        .unwrap();
        assert_eq!(plan.index, Some(2));
        assert_eq!(plan.delta, 144.0);
        assert_eq!(plan.height, 180.0);
    }

    #[test]
    fn page_requires_an_extent_and_region_keeps_document_fallback() {
        assert!(plan(Mode::Page, Direction::Down, &[], Some((100.0, 100.0))).is_none());
        assert!(plan(Mode::Page, Direction::Down, &[], Some((0.0, 300.0))).is_none());
        let fallback = plan(Mode::Region, Direction::Up, &[], Some((0.0, 300.0))).unwrap();
        assert_eq!(fallback.index, None);
        assert_eq!(fallback.delta, -1.0);
    }
}
