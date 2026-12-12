use super::{Reply, approval::only_keys};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Pending,
    Approved,
    Denied,
    Expired,
    Consumed,
    Invalidated,
}

impl Status {
    const NAMES: [(&'static str, Self); 6] = [
        ("pending", Self::Pending),
        ("approved", Self::Approved),
        ("denied", Self::Denied),
        ("expired", Self::Expired),
        ("consumed", Self::Consumed),
        ("invalidated", Self::Invalidated),
    ];

    fn parse(name: &str) -> Option<Self> {
        Self::NAMES
            .iter()
            .find(|(text, _)| *text == name)
            .map(|(_, status)| *status)
    }

    fn name(self) -> &'static str {
        Self::NAMES
            .iter()
            .find(|(_, status)| *status == self)
            .unwrap()
            .0
    }

    fn live(self) -> bool {
        matches!(self, Self::Pending | Self::Approved)
    }
}

#[derive(Clone, Copy)]
enum Event {
    Expire,
    Deny,
    Revoke,
    RevokeGrant,
    Queue,
    Modal,
    StandingGrant,
    Consume,
}

impl Event {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "expire" => Self::Expire,
            "deny" => Self::Deny,
            "revoke" => Self::Revoke,
            "revoke_grant" => Self::RevokeGrant,
            "queue" => Self::Queue,
            "modal" => Self::Modal,
            "standing_grant" => Self::StandingGrant,
            "consume" => Self::Consume,
            _ => return None,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Choice {
    Once,
    Site,
    Deny,
}

#[derive(Debug, Eq, PartialEq)]
enum Effect {
    None,
    CheckContext,
    ShowDialog,
    CreateGrant,
    UseGrant,
    Consumed,
}

impl Effect {
    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CheckContext => "check_context",
            Self::ShowDialog => "show_dialog",
            Self::CreateGrant => "create_grant",
            Self::UseGrant => "use_grant",
            Self::Consumed => "consumed",
        }
    }
}

struct Transition<'a> {
    status: Status,
    event: Event,
    now: i64,
    expires_at: i64,
    epoch: &'a str,
    active_epoch: &'a str,
    generation: u64,
    active_generation: u64,
    context_current: Option<bool>,
    scope_allowed: bool,
    choice: Option<Choice>,
    granted_by: Option<&'a str>,
    revoke_grant_id: Option<&'a str>,
}

#[derive(Debug, Eq, PartialEq)]
struct Outcome {
    status: Status,
    effect: Effect,
}

impl<'a> Transition<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        if !only_keys(
            value,
            &[
                "status",
                "event",
                "now",
                "expiresAt",
                "epoch",
                "activeEpoch",
                "generation",
                "activeGeneration",
                "contextCurrent",
                "scopeAllowed",
                "choice",
                "grantedBy",
                "revokeGrantId",
            ],
        ) {
            return None;
        }
        let choice = match value.get("choice").filter(|value| !value.is_null()) {
            Some(value) => Some(match value.as_str()? {
                "once" => Choice::Once,
                "site" => Choice::Site,
                "deny" => Choice::Deny,
                _ => return None,
            }),
            None => None,
        };
        let context_current = match value.get("contextCurrent").filter(|value| !value.is_null()) {
            Some(value) => Some(value.as_bool()?),
            None => None,
        };
        let optional_string = |key| {
            value
                .get(key)
                .map_or(Some(None), |value| value.as_str().map(Some))
        };
        Some(Self {
            status: Status::parse(value["status"].as_str()?)?,
            event: Event::parse(value["event"].as_str()?)?,
            now: value["now"].as_i64()?,
            expires_at: value["expiresAt"].as_i64()?,
            epoch: value["epoch"].as_str()?,
            active_epoch: value["activeEpoch"].as_str()?,
            generation: value["generation"].as_u64()?,
            active_generation: value["activeGeneration"].as_u64()?,
            context_current,
            choice,
            scope_allowed: value
                .get("scopeAllowed")
                .map_or(Some(false), Value::as_bool)?,
            granted_by: optional_string("grantedBy")?,
            revoke_grant_id: optional_string("revokeGrantId")?,
        })
    }

    fn apply(self) -> Outcome {
        use Event::*;
        use Status::*;

        let mut status = self.status;
        match self.event {
            Revoke if status.live() => status = Invalidated,
            RevokeGrant
                if status == Approved
                    && self.revoke_grant_id.is_some()
                    && self.granted_by == self.revoke_grant_id =>
            {
                status = Invalidated;
            }
            Deny if status == Pending => status = Denied,
            Expire | Consume | Queue | Modal
                if status.live()
                    && self.expires_at <= self.now
                    && (!matches!(self.event, Queue | Modal) || status == Pending) =>
            {
                status = Expired;
            }
            _ => {}
        }

        let same_context =
            self.epoch == self.active_epoch && self.generation == self.active_generation;
        let check_context = same_context
            && match self.event {
                Queue | Modal => status == Pending,
                Consume => status == Approved,
                StandingGrant => status == Pending && self.expires_at > self.now,
                _ => false,
            };
        if check_context && self.context_current.is_none() {
            return Outcome {
                status,
                effect: Effect::CheckContext,
            };
        }
        let current = check_context && self.context_current == Some(true);
        let (status, effect) = match self.event {
            Queue if status == Pending && current && self.scope_allowed => {
                (Pending, Effect::ShowDialog)
            }
            Queue if status == Pending => (Invalidated, Effect::None),
            Modal if current && self.choice == Some(Choice::Once) => (Approved, Effect::None),
            Modal if current && self.choice == Some(Choice::Site) && self.scope_allowed => {
                (Approved, Effect::CreateGrant)
            }
            Modal if status == Pending => (Denied, Effect::None),
            StandingGrant if current && self.scope_allowed => (Approved, Effect::UseGrant),
            Consume if current => (Consumed, Effect::Consumed),
            Consume if status == Pending => (Invalidated, Effect::None),
            _ => (status, Effect::None),
        };
        Outcome { status, effect }
    }
}

pub fn step(request: &Value) -> Reply {
    let outcome = Transition::parse(request)
        .ok_or_else(|| "invalid approval ticket event".to_owned())?
        .apply();
    Ok(json!({ "status": outcome.status.name(), "effect": outcome.effect.name() }))
}

#[cfg(test)]
mod tests;
