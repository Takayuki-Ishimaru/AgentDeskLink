use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    BlockedOnApproval,
    ReadyToResume,
    Completed,
    Failed,
    Cancelled,
}

impl Status {
    fn retained(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::BlockedOnApproval)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct State {
    status: Status,
    total: usize,
    attempted: usize,
    touched: i64,
    approval_step: Option<usize>,
    plan: Plan,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Plan {
    pub revisions: Vec<u64>,
    pub steps: Vec<Step>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Step {
    pub session: usize,
    pub expected_revision: Option<u64>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Instruction {
    Run {
        step_index: usize,
        expected_revision: u64,
    },
    Finish,
    Cancel,
}

impl State {
    pub fn new(touched: i64, plan: Plan) -> Option<Self> {
        let total = plan.steps.len();
        (total > 0 && plan.steps.iter().all(|s| s.session < plan.revisions.len())).then_some(Self {
            status: Status::Queued,
            total,
            attempted: 0,
            touched,
            approval_step: None,
            plan,
        })
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn retained(&self) -> bool {
        self.status.retained()
    }
}

pub fn next(state: &State, aborted: bool) -> Option<Instruction> {
    if state.status != Status::Running {
        return None;
    }
    if state.attempted == state.total {
        return Some(Instruction::Finish);
    }
    if aborted {
        return Some(Instruction::Cancel);
    }
    let step = state.plan.steps.get(state.attempted)?;
    Some(Instruction::Run {
        step_index: state.attempted,
        expected_revision: step
            .expected_revision
            .unwrap_or(*state.plan.revisions.get(step.session)?),
    })
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Start,
    StepCompleted { revision: u64 },
    StepFailed,
    Blocked,
    Completed,
    Failed { aborted: bool },
    Approval { sent: bool, now: i64 },
    Inspect { cancel: bool, now: i64, ttl: f64 },
    CancelApproval { now: i64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cancel {
    Controller,
    Approval,
}

#[derive(Serialize)]
pub struct Transition {
    pub state: State,
    pub retained: bool,
    pub expired: bool,
    pub next_step_index: Option<usize>,
    pub step_index: Option<usize>,
    pub mark_unexecuted_from: Option<usize>,
    pub cancel: Option<Cancel>,
    pub record_approval_error: bool,
}

pub fn transition(state: State, event: Event) -> Option<Transition> {
    use Event::*;
    use Status as S;
    if state.total == 0
        || state.attempted > state.total
        || state.approval_step.is_some_and(|i| i >= state.attempted)
    {
        return None;
    }
    let mut result = Transition {
        retained: state.status.retained(),
        state,
        expired: false,
        next_step_index: None,
        step_index: None,
        mark_unexecuted_from: None,
        cancel: None,
        record_approval_error: false,
    };
    let state = &mut result.state;
    match event {
        Start if state.status == S::Queued => state.status = S::Running,
        StepCompleted { .. } | StepFailed
            if state.status == S::Running && state.attempted < state.total =>
        {
            if let StepCompleted { revision } = event {
                let session = state.plan.steps.get(state.attempted)?.session;
                *state.plan.revisions.get_mut(session)? = revision;
            }
            result.step_index = Some(state.attempted);
            state.attempted += 1;
        }
        Blocked if state.status == S::Running && state.attempted < state.total => {
            result.step_index = Some(state.attempted);
            state.approval_step = result.step_index;
            state.attempted += 1;
            state.status = S::BlockedOnApproval;
            result.mark_unexecuted_from = Some(state.attempted);
        }
        Completed if state.status == S::Running && state.attempted == state.total => {
            state.status = S::Completed
        }
        Failed { aborted } if matches!(state.status, S::Queued | S::Running) => {
            state.status = if aborted { S::Cancelled } else { S::Failed };
            result.mark_unexecuted_from = Some(state.attempted);
        }
        Approval { sent, now } if state.approval_step.is_some() => {
            result.step_index = state.approval_step;
            let next = state.approval_step? + 1;
            if sent && state.status == S::BlockedOnApproval {
                state.status = if next < state.total {
                    S::ReadyToResume
                } else {
                    S::Completed
                };
                state.touched = now;
            }
            if !sent
                && matches!(
                    state.status,
                    S::BlockedOnApproval | S::ReadyToResume | S::Completed
                )
            {
                state.status = S::Failed;
                state.touched = now;
                result.record_approval_error = true;
            }
        }
        Inspect { cancel, now, ttl } => {
            result.expired =
                !state.status.retained() && (now.saturating_sub(state.touched) as f64) > ttl;
            if cancel && !result.expired {
                match state.status {
                    S::Queued | S::Running => result.cancel = Some(Cancel::Controller),
                    S::BlockedOnApproval | S::ReadyToResume => {
                        state.status = S::Cancelled;
                        state.touched = now;
                        result.cancel = Some(Cancel::Approval);
                    }
                    _ => {}
                }
            }
        }
        CancelApproval { now }
            if matches!(state.status, S::BlockedOnApproval | S::ReadyToResume) =>
        {
            state.status = S::Cancelled;
            state.touched = now;
        }
        _ => return None,
    }
    result.retained = state.status.retained();
    if matches!(state.status, S::BlockedOnApproval | S::ReadyToResume) {
        result.next_step_index = state
            .approval_step
            .map(|i| i + 1)
            .filter(|&i| i < state.total);
    }
    Some(result)
}
