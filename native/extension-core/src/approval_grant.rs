use super::{
    Reply,
    approval::{only_keys, site_write_scope, uuid},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

const MAX_GRANTS: usize = 16;
const TTL_MS: i64 = 30 * 60_000;
const JS_MAX_INTEGER: i64 = 9_007_199_254_740_991;
const MAX_BROKERS: usize = 32;

/// The standing-approval ledgers of every open broker, keyed by broker handle.
///
/// `dispatch` keeps one per thread behind `ledger`; the sidecar owns one and calls
/// `GrantLedgers::apply`, so the state does not depend on which thread runs a request.
#[derive(Default)]
pub struct GrantLedgers(BTreeMap<String, Vec<Value>>);

thread_local! {
    static LEDGERS: RefCell<GrantLedgers> = RefCell::new(GrantLedgers(BTreeMap::new()));
}

fn clock(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .filter(|&clock| (-JS_MAX_INTEGER..=JS_MAX_INTEGER).contains(&clock))
}

fn read_uuid(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| uuid(value))
}

struct Grant<'a> {
    id: &'a str,
    server_id: &'a str,
    origin: &'a str,
    created_at: i64,
    expires_at: i64,
    generation: u64,
    epoch: &'a str,
    uses: u64,
}

impl<'a> Grant<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        if !only_keys(
            value,
            &[
                "id",
                "serverId",
                "origin",
                "createdAt",
                "expiresAt",
                "generation",
                "epoch",
                "uses",
            ],
        ) {
            return None;
        }
        let created_at = clock(&value["createdAt"])?;
        let expires_at = clock(&value["expiresAt"])?;
        if created_at.checked_add(TTL_MS)? != expires_at {
            return None;
        }
        Some(Self {
            id: read_uuid(&value["id"])?,
            server_id: read_uuid(&value["serverId"])?,
            origin: value["origin"]
                .as_str()
                .filter(|origin| !origin.is_empty() && origin.encode_utf16().count() <= 256)?,
            created_at,
            expires_at,
            generation: value["generation"].as_u64()?,
            epoch: read_uuid(&value["epoch"])?,
            uses: value["uses"]
                .as_u64()
                .filter(|uses| (1..=JS_MAX_INTEGER as u64).contains(uses))?,
        })
    }

    fn live(&self, context: &Context<'_>) -> bool {
        self.expires_at > context.now
            && self.generation == context.generation
            && self.epoch == context.epoch
    }

    fn covers(&self, target: &Target<'_>) -> bool {
        self.server_id == target.server_id && self.origin == target.origin
    }
}

struct Context<'a> {
    now: i64,
    generation: u64,
    epoch: &'a str,
}

struct Target<'a> {
    server_id: &'a str,
    origin: &'a str,
}

impl<'a> Target<'a> {
    fn parse(ticket: &'a Value) -> Option<Self> {
        Some(Self {
            server_id: read_uuid(&ticket["serverId"])?,
            origin: site_write_scope(&ticket["summary"]).filter(|origin| !origin.is_empty())?,
        })
    }
}

fn prune(grants: &[Grant<'_>], context: &Context<'_>, request: &Value) -> Option<Value> {
    let current = request["current"].as_bool()?;
    let origins = request["allowedOrigins"].as_array()?;
    if origins.len() > MAX_GRANTS {
        return None;
    }
    let origins = origins
        .iter()
        .map(Value::as_str)
        .collect::<Option<BTreeSet<_>>>()?;
    let ended = grants
        .iter()
        .filter(|grant| !current || !grant.live(context) || !origins.contains(grant.origin))
        .map(|grant| grant.id)
        .collect::<Vec<_>>();
    Some(json!(ended))
}

fn create(grants: &[Grant<'_>], context: &Context<'_>, request: &Value) -> Option<Value> {
    let id = read_uuid(&request["id"])?;
    let target = Target::parse(&request["ticket"])?;
    let expires_at = context
        .now
        .checked_add(TTL_MS)
        .filter(|&expires| expires <= JS_MAX_INTEGER)?;
    if grants.iter().any(|grant| grant.id == id) {
        return None;
    }
    let (matching, others): (Vec<_>, Vec<_>) =
        grants.iter().partition(|grant| grant.covers(&target));
    let mut remove = matching.iter().map(|grant| grant.id).collect::<Vec<_>>();
    if others.len() >= MAX_GRANTS {
        // Equal creation times keep the existing insertion order.
        let oldest = others.iter().min_by_key(|grant| grant.created_at)?;
        remove.push(oldest.id);
    }
    Some(json!({
        "remove": remove,
        "grant": {
            "id": id, "serverId": target.server_id, "origin": target.origin,
            "createdAt": context.now, "expiresAt": expires_at, "generation": context.generation,
            "epoch": context.epoch, "uses": 1
        }
    }))
}

fn use_grant(grants: &[Grant<'_>], context: &Context<'_>, ticket: &Value) -> Option<Value> {
    let target = Target::parse(ticket)?;
    let grant = grants
        .iter()
        .find(|grant| grant.live(context) && grant.covers(&target))?;
    let uses = grant
        .uses
        .checked_add(1)
        .filter(|&uses| uses <= JS_MAX_INTEGER as u64)?;
    let time_left = grant.expires_at - context.now;
    let minutes_left = (time_left + 59_999) / 60_000;
    Some(json!({ "id": grant.id, "uses": uses, "minutesLeft": minutes_left }))
}

fn evaluate(request: &Value, event: &str, raw: &[Value]) -> Option<Value> {
    let context = Context {
        now: clock(&request["now"])?,
        generation: request["generation"].as_u64()?,
        epoch: read_uuid(&request["epoch"])?,
    };
    if raw.len() > MAX_GRANTS {
        return None;
    }
    let grants = raw.iter().map(Grant::parse).collect::<Option<Vec<_>>>()?;
    if grants
        .iter()
        .map(|grant| grant.id)
        .collect::<BTreeSet<_>>()
        .len()
        != grants.len()
    {
        return None;
    }
    match event {
        "prune" => prune(&grants, &context, request),
        "create" => create(&grants, &context, request),
        "use" => Some(use_grant(&grants, &context, &request["ticket"]).unwrap_or(Value::Null)),
        "revoke" => {
            let id = read_uuid(&request["id"])?;
            Some(json!(
                grants
                    .iter()
                    .find(|grant| grant.id == id && grant.live(&context))
                    .map(|grant| grant.id)
            ))
        }
        _ => None,
    }
}

fn remove_records(records: &mut Vec<Value>, ids: &[Value]) -> Vec<Value> {
    records
        .extract_if(.., |record| ids.contains(&record["id"]))
        .collect()
}

fn apply(records: &mut [Value], request: &Value) -> Option<Value> {
    let expected = &request["plan"];
    let plan = evaluate(request, "use", records)?;
    let Some(id) = read_uuid(&plan["id"]) else {
        return Some(Value::Null);
    };
    if expected["id"] != plan["id"]
        || expected["uses"] != plan["uses"]
        || expected["epoch"] != request["epoch"]
        || expected["generation"] != request["generation"]
    {
        return Some(Value::Null);
    }
    let record = records.iter_mut().find(|record| record["id"] == id)?;
    record["uses"] = plan["uses"].clone();
    Some(plan)
}

fn edit_ledger(records: &mut Vec<Value>, request: &Value, event: &str) -> Option<Value> {
    match event {
        "list" => {
            let mut view = records.iter().collect::<Vec<_>>();
            view.sort_by_key(|record| record["createdAt"].as_i64());
            Some(json!(view))
        }
        "clear" => {
            let count = records.len();
            records.clear();
            Some(json!(count))
        }
        "create" => {
            let plan = evaluate(request, event, records)?;
            let removed = remove_records(records, plan["remove"].as_array()?);
            let grant = plan["grant"].clone();
            records.push(grant.clone());
            Some(json!({"grant":grant,"remove":removed}))
        }
        "prune" => {
            let ids = evaluate(request, event, records)?;
            Some(json!(remove_records(records, ids.as_array()?)))
        }
        "revoke" => {
            let id = evaluate(request, event, records)?;
            Some(remove_records(records, &[id]).pop().unwrap_or(Value::Null))
        }
        "use" => {
            let mut plan = evaluate(request, event, records)?;
            if !plan.is_null() {
                plan["epoch"] = request["epoch"].clone();
                plan["generation"] = request["generation"].clone();
            }
            Some(plan)
        }
        "apply" => apply(records, request),
        _ => None,
    }
}

pub fn ledger(request: &Value) -> Reply {
    LEDGERS.with_borrow_mut(|ledgers| ledgers.apply(request))
}

impl GrantLedgers {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process one ledger event (operation 25) against this set of ledgers.
    pub fn apply(&mut self, request: &Value) -> Reply {
        run(&mut self.0, request)
            .ok_or_else(|| "invalid standing approval grant ledger event".to_owned())
    }
}

fn run(ledgers: &mut BTreeMap<String, Vec<Value>>, request: &Value) -> Option<Value> {
    {
        if !only_keys(request, &["handle", "event", "now", "generation", "epoch", "allowedOrigins", "current", "id", "ticket", "plan"]) {
            return None;
        }
        let handle = read_uuid(&request["handle"])?;
        let event = request["event"].as_str()?;
        match event {
            "open" => {
                if ledgers.contains_key(handle) || ledgers.len() >= MAX_BROKERS {
                    return None;
                }
                ledgers.insert(handle.to_owned(), Vec::new());
                Some(Value::Null)
            }
            "close" => ledgers.remove(handle).map(|_| Value::Null),
            _ => edit_ledger(ledgers.get_mut(handle)?, request, event),
        }
    }
}

#[cfg(test)]
mod tests;
