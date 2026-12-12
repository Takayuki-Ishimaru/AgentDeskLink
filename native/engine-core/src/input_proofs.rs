//! Session-bound, single-use physical input confirmations.

use serde::{Deserialize, Serialize};
use std::{collections::HashMap, string::FromUtf16Error};

pub const DEFAULT_MAX_PROOFS: u64 = 32;
const MAX_ID_LENGTH: usize = 128;
const MAX_ROLE_LENGTH: usize = 100;
const MAX_NAME_LENGTH: usize = 512;
const MAX_TTL_MS: u64 = 30_000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Text in the engine's public JS boundary is compared by exact UTF-16 code unit.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Text(Vec<u16>);

impl Text {
    pub fn from_units(units: Vec<u16>) -> Self {
        Self(units)
    }

    pub fn as_units(&self) -> &[u16] {
        &self.0
    }

    /// Native callers use scalar text; a malformed UTF-16 buffer never becomes an alias.
    pub fn to_utf8(&self) -> Result<String, FromUtf16Error> {
        String::from_utf16(self.as_units())
    }

    fn bounded(&self, max: usize, allow_empty: bool) -> bool {
        self.0.len() <= max && (allow_empty || !self.0.is_empty())
    }
}

impl From<&str> for Text {
    fn from(value: &str) -> Self {
        Self(value.encode_utf16().collect())
    }
}

impl From<String> for Text {
    fn from(value: String) -> Self {
        Self::from(value.as_str())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Click,
    Fill,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Target {
    pub role: Text,
    pub name: Text,
}

pub struct Request {
    pub session_id: Text,
    pub native_id: Text,
    pub action: Action,
    pub revision: u64,
    pub target: Target,
    pub ttl_ms: u64,
    pub started_at: f64,
}

#[derive(Debug)]
pub struct Ticket {
    pub confirmation_id: String,
    pub expires_in_ms: f64,
}

#[derive(Debug)]
pub struct Proof {
    pub session_id: Text,
    pub native_id: Text,
    pub action: Action,
    pub revision: u64,
    pub target: Target,
    pub expires_at_ms: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidArgument,
    TargetNotFound,
    StaleState,
    ResourceLimit,
}

impl Error {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidArgument => "E_INVALID_ARGUMENT",
            Self::TargetNotFound => "E_TARGET_NOT_FOUND",
            Self::StaleState => "E_STALE_STATE",
            Self::ResourceLimit => "E_RESOURCE_LIMIT",
        }
    }
}

impl Request {
    fn validate(&self) -> Result<(), Error> {
        if !self.session_id.bounded(MAX_ID_LENGTH, false)
            || !self.native_id.bounded(MAX_ID_LENGTH, false)
            || !(1..=MAX_SAFE_INTEGER).contains(&self.revision)
            || !self.target.role.bounded(MAX_ROLE_LENGTH, false)
            || !self.target.name.bounded(MAX_NAME_LENGTH, true)
            || !valid_window(self.started_at, self.ttl_ms)
        {
            return Err(Error::InvalidArgument);
        }
        Ok(())
    }
}

fn valid_window(started_at: f64, ttl_ms: u64) -> bool {
    started_at.is_finite() && (1..=MAX_TTL_MS).contains(&ttl_ms)
}

fn expiry(started_at: f64, ttl_ms: u64, now: f64) -> Result<f64, Error> {
    let expires_at = started_at + ttl_ms as f64;
    // The preparation window starts before input capture and is checked before admission.
    if expires_at <= now {
        return Err(Error::StaleState);
    }
    if started_at > now {
        return Err(Error::InvalidArgument);
    }
    Ok(expires_at)
}

struct Entry {
    confirmation_id: String,
    proof: Proof,
}

pub struct Store {
    max_proofs: u64,
    entries: HashMap<Text, Entry>,
}

impl Store {
    pub fn new(max_proofs: u64) -> Result<Self, Error> {
        if !(1..=MAX_SAFE_INTEGER).contains(&max_proofs) {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            max_proofs,
            entries: HashMap::new(),
        })
    }

    pub fn issue(
        &mut self,
        request: Request,
        mut now: impl FnMut() -> f64,
        make_id: impl FnOnce() -> String,
    ) -> Result<Ticket, Error> {
        request.validate()?;
        let issued_at = now();
        let expires_at_ms = expiry(request.started_at, request.ttl_ms, issued_at)?;
        self.prune(now());
        if !self.entries.contains_key(&request.session_id)
            && self.entries.len() as u64 >= self.max_proofs
        {
            return Err(Error::ResourceLimit);
        }
        let confirmation_id = make_id();
        self.entries.insert(
            request.session_id.clone(),
            Entry {
                confirmation_id: confirmation_id.clone(),
                proof: Proof {
                    session_id: request.session_id,
                    native_id: request.native_id,
                    action: request.action,
                    revision: request.revision,
                    target: request.target,
                    expires_at_ms,
                },
            },
        );
        Ok(Ticket {
            confirmation_id,
            expires_in_ms: expires_at_ms - issued_at,
        })
    }

    pub fn consume(
        &mut self,
        session_id: &Text,
        confirmation_id: &Text,
        now: impl FnOnce() -> f64,
    ) -> Result<Proof, Error> {
        let entry = self.entries.get(session_id).ok_or(Error::TargetNotFound)?;
        if entry.proof.expires_at_ms <= now() {
            self.entries.remove(session_id);
            return Err(Error::StaleState);
        }
        if !entry
            .confirmation_id
            .encode_utf16()
            .eq(confirmation_id.as_units().iter().copied())
        {
            return Err(Error::TargetNotFound);
        }
        self.entries
            .remove(session_id)
            .map(|entry| entry.proof)
            .ok_or(Error::TargetNotFound)
    }

    pub fn invalidate_session(&mut self, session_id: &Text) {
        self.entries.remove(session_id);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn prune(&mut self, now: f64) -> usize {
        let previous = self.entries.len();
        self.entries.retain(|_, entry| {
            !matches!(
                entry.proof.expires_at_ms.partial_cmp(&now),
                Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            )
        });
        previous - self.entries.len()
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod wire;
