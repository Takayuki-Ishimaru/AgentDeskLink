use super::{Action, Error, Request, Store, Target, Text, expiry, valid_window};
use serde::Deserialize;
use serde_json::{Value, json};

// Transport clock values without decimal rounding or loss of nonfinite test clocks.
#[derive(Clone, Copy, Deserialize)]
#[serde(transparent)]
struct FloatBits([u32; 2]);

impl FloatBits {
    fn number(self) -> f64 {
        let [high, low] = self.0;
        f64::from_bits(u64::from(high) << 32 | u64::from(low))
    }

    fn encode(number: f64) -> [u32; 2] {
        let bits = number.to_bits();
        [(bits >> 32) as u32, bits as u32]
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    session_id: Text,
    native_id: Text,
    action: Action,
    revision: u64,
    target: Target,
    ttl_ms: u64,
    started_at: FloatBits,
}

impl From<Fields> for Request {
    fn from(fields: Fields) -> Self {
        Self {
            session_id: fields.session_id,
            native_id: fields.native_id,
            action: fields.action,
            revision: fields.revision,
            target: fields.target,
            ttl_ms: fields.ttl_ms,
            started_at: fields.started_at.number(),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Command {
    Init {
        max_proofs: u64,
    },
    Validate {
        request: Fields,
    },
    Window {
        started_at: FloatBits,
        ttl_ms: u64,
        now: FloatBits,
    },
    Issue {
        request: Fields,
        now: FloatBits,
        prune_now: FloatBits,
        confirmation_id: String,
    },
    Has {
        session_id: Text,
    },
    Consume {
        session_id: Text,
        confirmation_id: Text,
        now: FloatBits,
    },
    Invalidate {
        session_id: Text,
    },
    Clear {},
    Prune {
        now: FloatBits,
    },
}

impl Command {
    fn apply(self, slot: &mut Option<Store>) -> Result<Value, Error> {
        if let Self::Init { max_proofs } = self {
            if slot.is_some() {
                return Err(Error::InvalidArgument);
            }
            *slot = Some(Store::new(max_proofs)?);
            return Ok(Value::Null);
        }
        let store = slot.as_mut().ok_or(Error::InvalidArgument)?;
        match self {
            Self::Validate { request } => {
                Request::from(request).validate()?;
                Ok(Value::Null)
            }
            Self::Window {
                started_at,
                ttl_ms,
                now,
            } => {
                let started_at = started_at.number();
                if !valid_window(started_at, ttl_ms) {
                    return Err(Error::InvalidArgument);
                }
                expiry(started_at, ttl_ms, now.number())?;
                Ok(Value::Null)
            }
            Self::Issue {
                request,
                now,
                prune_now,
                confirmation_id,
            } => {
                let mut initial = Some(now.number());
                let ticket = store.issue(
                    request.into(),
                    || initial.take().unwrap_or_else(|| prune_now.number()),
                    || confirmation_id,
                )?;
                Ok(json!({
                    "confirmation_id": ticket.confirmation_id,
                    "expires_in_ms": FloatBits::encode(ticket.expires_in_ms)
                }))
            }
            Self::Has { session_id } => Ok(json!(store.entries.contains_key(&session_id))),
            Self::Consume {
                session_id,
                confirmation_id,
                now,
            } => {
                let proof = store.consume(&session_id, &confirmation_id, || now.number())?;
                Ok(json!({
                    "session_id": proof.session_id, "native_id": proof.native_id,
                    "action": proof.action, "revision": proof.revision, "target": proof.target,
                    "expires_at_ms": FloatBits::encode(proof.expires_at_ms)
                }))
            }
            Self::Invalidate { session_id } => {
                store.invalidate_session(&session_id);
                Ok(Value::Null)
            }
            Self::Clear {} => {
                store.clear();
                Ok(Value::Null)
            }
            Self::Prune { now } => Ok(json!(store.prune(now.number()))),
            Self::Init { .. } => unreachable!(),
        }
    }
}

pub(crate) fn run(slot: &mut Option<Store>, input: &[u8]) -> Option<Vec<u8>> {
    let result = serde_json::from_slice::<Command>(input)
        .map_err(|_| Error::InvalidArgument)
        .and_then(|command| command.apply(slot));
    serde_json::to_vec(&match result {
        Ok(value) => json!({ "result": value }),
        Err(error) => json!({ "error": error.code() }),
    })
    .ok()
}
