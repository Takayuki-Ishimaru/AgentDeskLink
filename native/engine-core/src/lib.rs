use serde::{Deserialize, Serialize};

mod action;
pub mod action_classifier;
pub mod input_proofs;
pub mod privacy;
#[cfg(test)]
mod effects;
pub mod native_tasks;
pub mod observation_page;
pub mod observation_query;
pub mod task;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    NewTask {
        now: i64,
        plan: task::Plan,
    },
    Task {
        state: task::State,
        event: task::Event,
    },
    NextTaskStep {
        state: task::State,
        aborted: bool,
    },
    ValidateAction {
        facts: action::Facts,
    },
    NormalizeLabel {
        label: String,
    },
    MatchLabelList {
        label: String,
        entries: Vec<String>,
    },
    ClassifyLabel {
        facts: action_classifier::ActionFacts,
        action: String,
        value: Option<String>,
        lists: action_classifier::LabelLists,
    },
    ContainableLabel {
        facts: action_classifier::ActionFacts,
        action: String,
        value: Option<String>,
        verdict: action_classifier::Verdict,
    },
    MoneyLabel {
        label: String,
    },
    MoneyUrl {
        url: String,
    },
}

pub fn dispatch(input: &[u8]) -> Option<Vec<u8>> {
    match serde_json::from_slice(input).ok()? {
        Request::NewTask { now, plan } => to_json(task::State::new(now, plan)?),
        Request::Task { state, event } => to_json(task::transition(state, event)?),
        Request::NextTaskStep { state, aborted } => to_json(task::next(&state, aborted)?),
        Request::ValidateAction { facts } => to_json(action::invalid_field(&facts)),
        Request::NormalizeLabel { label } => to_json(action_classifier::normalize_label(&label)),
        Request::MatchLabelList { label, entries } => {
            to_json(action_classifier::label_matches_list(&label, &entries))
        }
        Request::ClassifyLabel {
            facts,
            action,
            value,
            lists,
        } => to_json(action_classifier::classify(
            &facts,
            action_classifier::ActionKind::from_action(&action, value.as_deref()),
            &lists,
        )),
        Request::ContainableLabel {
            facts,
            action,
            value,
            verdict,
        } => to_json(action_classifier::is_containable(
            &facts,
            action_classifier::ActionKind::from_action(&action, value.as_deref()),
            &verdict,
        )),
        Request::MoneyLabel { label } => to_json(action_classifier::is_money_like(&label)),
        Request::MoneyUrl { url } => to_json(action_classifier::is_money_like_url(&url)),
    }
}

fn to_json(value: impl Serialize) -> Option<Vec<u8>> {
    serde_json::to_vec(&value).ok()
}
