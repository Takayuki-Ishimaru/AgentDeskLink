//! P4. Approval broker (replaces `approval-broker.ts` and
//! `approval-native.ts`).
//!
//! Holds the ticket table, the limits (16 servers, 16 pending, 8 per server),
//! the standing site grants and their timers, and serves the approval HTTP
//! endpoint in this process (`crate::approval_host::serve`). The HTTP
//! protocol the MCP server speaks (`crate::approval`,
//! `docs/OPERATION_APPROVALS.md`) is unchanged.
//!
//! # What cannot be forged
//!
//! * A request is approved only by the answer to a modal this module asked
//!   the shim to show (`VsCode::ui_message`), or by a standing grant that
//!   such a modal created. There is no HTTP call, probe or panel message that
//!   approves.
//! * The bearer token (43 characters from the system's random source,
//!   compared in constant time) is created here, lives in `Host` and leaves
//!   the process once, inside [`Credentials`], for the MCP definition. It is
//!   never logged.
//! * The token, its generation number, the active epoch, the tickets and the
//!   grants are all behind the one state lock. [`revoke`] replaces the token
//!   and invalidates everything in a single critical section, and the
//!   listener asks this module for every request, so no request is served
//!   for a token that has been replaced and nothing is published for a token
//!   the listener does not serve.
//! * A new sidecar starts with a new token, a new port, generation 0 and no
//!   epoch. Until `provider` publishes with the fresh operation-control
//!   epoch, every request is refused; what an earlier sidecar handed out is
//!   useless (design 2.2).
//!
//! # Threads
//!
//! HTTP connections run on the listener's threads and take the state lock for
//! one request. Modals run on `Lane::ApprovalModal`, one at a time, with a
//! `Cancel` that is triggered when the ticket stops being pending (revoked,
//! expired, cancelled by the server); an answer that arrives after that is
//! ignored. Nothing here waits for the shim while it holds the lock.
//!
//! # What `settings` / `policy` / `provider` (P3) provide
//!
//! The broker does not read settings. It asks a [`Gate`] for the [`Facts`] it
//! needs; P3 registers one with [`set_gate`]. Without a gate nothing is
//! published. P3 calls [`credentials`] when it builds a definition and
//! [`revoke`] whenever the policy or the operation-control epoch changes.

use super::{
    approval_dialog::{self, Choice},
    approval_text,
    host::{Cancel, Cause, Context, Host, HostChange, Init, Lane, Revocation, UiMessage},
    wire::RpcError,
};
use crate::approval_host::{self, Listener, Owner, Reply, Request, Token};
use adl_extension_core::{GrantLedgers, approval_ticket_step, launch_conflict, parse_approval};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fmt,
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;
use uuid::Uuid;

/// AI servers (Engine instances) one credential generation serves.
pub const MAX_SERVERS: usize = 16;
/// Requests waiting for a decision, in total and per server.
pub const MAX_PENDING: usize = 16;
pub const MAX_PENDING_PER_SERVER: usize = 8;
/// Tickets kept, tombstones included, until their expiry.
const MAX_ENTRIES: usize = 1024;
const MAX_PAYLOAD_BYTES: usize = 3 * 65_536;

// ---------------------------------------------------------------------------
// The seam to settings and policy
// ---------------------------------------------------------------------------

/// What the current settings allow, as far as approvals are concerned.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The approval host may serve `epoch` right now: the workspace is
    /// enabled, trusted, has folders and is still the workspace the
    /// definition was published for, the permission settings are valid,
    /// operations are not stopped, `epoch` is the operation-control epoch,
    /// and the operation target cannot operate the VS Code host
    /// (`launch::conflict`). False refuses new requests, shows no modal and
    /// lets no approved ticket be consumed.
    pub current: bool,
    /// The workspace named in the modal (folder URIs, one per line).
    pub owner: String,
    /// Browser origins a request may name (`effective.browserOrigins`).
    pub origins: Vec<String>,
    /// `allowAllBrowserOrigins`.
    pub all_origins: bool,
    /// Desktop application ids a request may name; empty without a helper.
    pub applications: Vec<String>,
}

/// Evaluated inside the state lock for every request, so it must only read
/// `host` and must not block.
pub trait Gate: Send + Sync {
    /// The facts for `epoch`: the epoch about to be published, or the one the
    /// broker last published.
    fn facts(&self, host: &Host, init: &Init, epoch: &str) -> Facts;
}

/// What the MCP server needs to reach the broker. `Debug` hides the token.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub url: String,
    pub token: String,
    pub epoch: String,
}

impl Credentials {
    /// The three environment variables of the MCP definition.
    pub fn env(&self) -> [(&'static str, &str); 3] {
        [
            ("ADL_APPROVAL_URL", &self.url),
            ("ADL_APPROVAL_TOKEN", &self.token),
            ("ADL_APPROVAL_EPOCH", &self.epoch),
        ]
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("url", &self.url)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// A live standing grant, as the panel lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SiteGrant {
    pub id: String,
    pub origin: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub uses: u64,
}

impl SiteGrant {
    /// The shape the webview has always received.
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "origin": self.origin, "scope": "site_writes",
            "created_at": self.created_at, "expires_at": self.expires_at, "uses": self.uses,
        })
    }
}

type GrantsListener = Arc<dyn Fn() + Send + Sync>;
type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// This module's part of `Host`: token, generation, tickets, grants.
#[derive(Default)]
pub struct State {
    broker: Option<Broker>,
    gate: Option<Arc<dyn Gate>>,
    probe: Option<Arc<ProbeGate>>,
    grants_changed: Option<GrantsListener>,
    clock: Option<Clock>,
}

impl State {
    fn now(&self) -> i64 {
        match &self.clock {
            Some(clock) => clock(),
            None => SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
                }),
        }
    }
}

// ---------------------------------------------------------------------------
// Tickets
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Pending,
    Approved,
    Denied,
    Expired,
    Consumed,
    Invalidated,
}

impl Status {
    const ALL: [(Self, &'static str); 6] = [
        (Self::Pending, "pending"),
        (Self::Approved, "approved"),
        (Self::Denied, "denied"),
        (Self::Expired, "expired"),
        (Self::Consumed, "consumed"),
        (Self::Invalidated, "invalidated"),
    ];

    fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(status, _)| *status == self)
            .map_or("invalidated", |(_, name)| name)
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, text)| *text == name)
            .map(|(status, _)| *status)
    }

    fn live(self) -> bool {
        matches!(self, Self::Pending | Self::Approved)
    }
}

struct Entry {
    id: String,
    server_id: String,
    epoch: String,
    binding: String,
    expires_at: i64,
    /// Validated and masked; shown in the modal and matched against grants.
    summary: Value,
    status: Status,
    generation: u64,
    /// The grant that approved this ticket, or that was created with it.
    granted_by: Option<String>,
}

impl Entry {
    fn desktop(&self) -> bool {
        self.summary["surface"] == "desktop"
    }

    fn grant_origin(&self) -> Option<&str> {
        self.summary["grant"]["origin"].as_str()
    }

    fn ticket(&self) -> Value {
        json!({ "serverId": self.server_id, "summary": self.summary })
    }

    fn server(&self) -> &str {
        short(&self.server_id)
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// An event of the ticket rules (`adl_extension_core`, operation 24).
enum Event<'a> {
    Expire,
    Deny,
    Revoke,
    RevokeGrant(&'a str),
    /// The ticket reached the front of the modal queue; is its scope allowed.
    Queue(bool),
    Modal(Choice),
    StandingGrant,
    Consume,
}

impl Event<'_> {
    fn name(&self) -> &'static str {
        match self {
            Self::Expire => "expire",
            Self::Deny => "deny",
            Self::Revoke => "revoke",
            Self::RevokeGrant(_) => "revoke_grant",
            Self::Queue(_) => "queue",
            Self::Modal(_) => "modal",
            Self::StandingGrant => "standing_grant",
            Self::Consume => "consume",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    None,
    ShowDialog,
    CreateGrant,
    UseGrant,
    Consumed,
}

/// The rules answered something this module does not understand.
struct RuleError;

// ---------------------------------------------------------------------------
// The broker
// ---------------------------------------------------------------------------

struct Modal {
    id: String,
    cancel: Cancel,
}

struct Broker {
    /// `None` once the listener is closed or lost; nothing is published then.
    listener: Option<Listener>,
    url: String,
    token: Token,
    /// Counts revocations. A request authorised for an older value is refused.
    generation: u64,
    /// The epoch of the last publication; `None` after a revocation.
    epoch: Option<String>,
    entries: HashMap<String, Entry>,
    server_ids: HashSet<String>,
    ledgers: GrantLedgers,
    ledger: Option<String>,
    disposed: bool,
    modal: Option<Modal>,
    grant_timer: bool,
}

/// Work that must happen after the state lock is released.
#[derive(Default)]
struct After {
    /// Tickets that need a modal.
    queue: Vec<String>,
    /// Modals to withdraw.
    cancel: Vec<Cancel>,
    grants_changed: bool,
    start_grant_timer: bool,
    /// Closed (and its thread joined) outside the lock.
    listener: Option<Listener>,
}

/// One critical section over the broker.
struct Op<'a> {
    broker: &'a mut Broker,
    facts: &'a Facts,
    context: &'a Context,
    now: i64,
    after: After,
}

impl Op<'_> {
    /// `contextCurrent` of the old broker: published, and still allowed.
    fn current(&self) -> bool {
        self.broker.epoch.is_some() && self.facts.current
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        let Ok(url) = Url::parse(origin) else {
            return false;
        };
        matches!(url.scheme(), "http" | "https")
            && url.origin().ascii_serialization() == origin
            && url.username().is_empty()
            && url.password().is_none()
            && (self.facts.all_origins
                || self.facts.origins.iter().any(|allowed| allowed == origin))
    }

    /// The origin or application the request names is still allowed.
    fn scope_allowed(&self, entry: &Entry) -> bool {
        if entry.desktop() {
            let application = entry.summary["application"].as_str().unwrap_or_default();
            self.facts
                .applications
                .iter()
                .any(|allowed| allowed == application)
        } else {
            self.origin_allowed(entry.summary["origin"].as_str().unwrap_or_default())
        }
    }

    // --- grants ------------------------------------------------------------

    /// One event of the grant ledger (operation 25). `None` when there is no
    /// ledger, no epoch, or the ledger refuses the event.
    fn ledger(&mut self, mut command: Value) -> Option<Value> {
        let handle = self.broker.ledger.clone()?;
        command["handle"] = json!(handle);
        command["now"] = json!(self.now);
        command["generation"] = json!(self.broker.generation);
        if let Some(epoch) = &self.broker.epoch {
            command["epoch"] = json!(epoch);
        }
        self.broker.ledgers.apply(&command).ok()
    }

    fn grant_records(&mut self) -> Vec<Value> {
        match self.ledger(json!({"event": "list"})) {
            Some(Value::Array(records)) => records,
            _ => Vec::new(),
        }
    }

    /// Ends every grant that is expired, from an older generation or epoch,
    /// or whose origin is no longer allowed.
    fn prune_grants(&mut self) {
        let records = self.grant_records();
        if records.is_empty() {
            return;
        }
        let current = self.current();
        let mut allowed: Vec<&str> = Vec::new();
        if current {
            for record in &records {
                let origin = record["origin"].as_str().unwrap_or_default();
                if self.origin_allowed(origin) && !allowed.contains(&origin) {
                    allowed.push(origin);
                }
            }
        }
        let ended = if self.broker.epoch.is_some() {
            self.ledger(json!({"event": "prune", "current": current, "allowedOrigins": allowed}))
        } else {
            // Without an epoch nothing can be live.
            self.ledger(json!({"event": "clear"}))
                .map(|_| json!(records))
        };
        let ended = ended
            .and_then(|ended| ended.as_array().cloned())
            .unwrap_or_default();
        for grant in &ended {
            self.context.log.info(format!(
                "site grant ended: {} for server {} ({} uses)",
                approval_text::visible(grant["origin"].as_str().unwrap_or_default()),
                short(grant["serverId"].as_str().unwrap_or_default()),
                grant["uses"]
            ));
        }
        if !ended.is_empty() {
            self.after.grants_changed = true;
        }
    }

    fn clear_grants(&mut self) {
        let count = self
            .ledger(json!({"event": "clear"}))
            .and_then(|count| count.as_u64())
            .unwrap_or(0);
        if count > 0 {
            self.context
                .log
                .info(format!("site grants cleared ({count})"));
            self.after.grants_changed = true;
        }
    }

    /// Creates the grant the modal's site item stands for. The modal approval
    /// is also the first use.
    fn create_grant(&mut self, entry: &mut Entry) -> bool {
        if self.broker.ledger.is_none() {
            let handle = Uuid::new_v4().to_string();
            if self
                .broker
                .ledgers
                .apply(&json!({"handle": handle, "event": "open"}))
                .is_err()
            {
                return false;
            }
            self.broker.ledger = Some(handle);
        }
        let id = Uuid::new_v4().to_string();
        let Some(created) =
            self.ledger(json!({"event": "create", "id": id, "ticket": entry.ticket()}))
        else {
            return false;
        };
        let grant = &created["grant"];
        entry.granted_by = Some(id);
        self.context.log.info(format!(
            "site grant created: {} for server {} (30 min; ends with the permission generation)",
            approval_text::visible(grant["origin"].as_str().unwrap_or_default()),
            entry.server()
        ));
        self.after.grants_changed = true;
        self.after.start_grant_timer = true;
        true
    }

    /// Approves `entry` with a live grant for the same server and destination
    /// origin, while the ticket still belongs to the active context.
    fn approve_using_grant(&mut self, entry: &mut Entry) -> Result<bool, RuleError> {
        self.prune_grants();
        if entry.grant_origin().is_none() || self.broker.ledger.is_none() {
            return Ok(false);
        }
        Ok(self.step(entry, Event::StandingGrant)? == Effect::UseGrant)
    }

    // --- ticket transitions ------------------------------------------------

    /// Applies one event to `entry` through the ticket rules. The rules ask
    /// for the context when the outcome depends on it; grants are committed
    /// only when the rules approve and the ticket is still live here.
    fn step(&mut self, entry: &mut Entry, event: Event<'_>) -> Result<Effect, RuleError> {
        let mut request = json!({
            "status": entry.status.name(),
            "event": event.name(),
            "now": self.now,
            "expiresAt": entry.expires_at,
            "epoch": entry.epoch,
            "generation": entry.generation,
            "activeEpoch": self.broker.epoch.as_deref().unwrap_or_default(),
            "activeGeneration": self.broker.generation,
        });
        let mut scope_allowed = None;
        match &event {
            Event::Queue(allowed) => scope_allowed = Some(*allowed),
            Event::Modal(choice) => request["choice"] = json!(choice.wire()),
            Event::RevokeGrant(id) => {
                request["revokeGrantId"] = json!(id);
                if let Some(granted_by) = &entry.granted_by {
                    request["grantedBy"] = json!(granted_by);
                }
            }
            _ => {}
        }
        let invoke = |request: &mut Value, current: Option<bool>, scope: Option<bool>| {
            if let Some(current) = current {
                request["contextCurrent"] = json!(current);
            }
            if let Some(scope) = scope {
                request["scopeAllowed"] = json!(scope);
            }
            let next = approval_ticket_step(request).map_err(|_| RuleError)?;
            let status = next["status"]
                .as_str()
                .and_then(Status::parse)
                .ok_or(RuleError)?;
            let effect = next["effect"].as_str().ok_or(RuleError)?.to_owned();
            Ok::<_, RuleError>((status, effect))
        };
        let (mut status, mut effect) = invoke(&mut request, None, scope_allowed)?;
        let mut plan = None;
        if effect == "check_context" {
            let current = self.current();
            if current {
                match &event {
                    Event::StandingGrant => {
                        let covered = entry
                            .grant_origin()
                            .is_some_and(|origin| self.origin_allowed(origin));
                        if covered {
                            plan = self
                                .ledger(json!({"event": "use", "ticket": entry.ticket()}))
                                .filter(|plan| !plan.is_null());
                        }
                        scope_allowed = Some(plan.is_some());
                    }
                    Event::Modal(Choice::Site) => {
                        scope_allowed = Some(
                            approval_dialog::offered_site(&entry.summary)
                                .is_some_and(|origin| self.origin_allowed(origin)),
                        );
                    }
                    _ => {}
                }
            }
            (status, effect) = invoke(&mut request, Some(current), scope_allowed)?;
        }
        let effect = match effect.as_str() {
            "none" => Effect::None,
            "show_dialog" => Effect::ShowDialog,
            "create_grant" => Effect::CreateGrant,
            "use_grant" => Effect::UseGrant,
            "consumed" => Effect::Consumed,
            _ => return Err(RuleError),
        };
        if matches!(effect, Effect::CreateGrant | Effect::UseGrant) {
            let live = !self.broker.disposed
                && entry.status == Status::Pending
                && entry.expires_at > self.now
                && entry.generation == self.broker.generation
                && self.broker.epoch.as_deref() == Some(entry.epoch.as_str());
            let committed = live
                && match effect {
                    Effect::CreateGrant => self.create_grant(entry),
                    _ => self.apply_grant(entry, plan),
                };
            if !committed {
                return Ok(Effect::None);
            }
        }
        entry.status = status;
        Ok(effect)
    }

    fn apply_grant(&mut self, entry: &mut Entry, plan: Option<Value>) -> bool {
        let Some(plan) = plan else {
            return false;
        };
        let applied = self
            .ledger(json!({"event": "apply", "ticket": entry.ticket(), "plan": plan}))
            .filter(|applied| !applied.is_null());
        let Some(applied) = applied else {
            return false;
        };
        entry.granted_by = applied["id"].as_str().map(str::to_owned);
        self.context.log.info(format!(
            "approval {} approved by site grant {} ({}, server {}, use {}, {} min left)",
            entry.id,
            approval_text::visible(entry.grant_origin().unwrap_or_default()),
            approval_text::visible(entry.summary["action"].as_str().unwrap_or_default()),
            entry.server(),
            applied["uses"],
            applied["minutesLeft"]
        ));
        self.after.grants_changed = true;
        true
    }

    /// Fails closed when the rules cannot resolve a ticket.
    fn deny_pending(&mut self, entry: &mut Entry) {
        if entry.status == Status::Pending && self.step(entry, Event::Deny).is_err() {
            entry.status = Status::Invalidated;
        }
    }

    /// Runs `action` on a stored ticket.
    fn with_entry<R>(
        &mut self,
        id: &str,
        action: impl FnOnce(&mut Self, &mut Entry) -> R,
    ) -> Option<R> {
        let mut entry = self.broker.entries.remove(id)?;
        let result = action(self, &mut entry);
        self.broker.entries.insert(entry.id.clone(), entry);
        Some(result)
    }

    fn each_entry(&mut self, mut action: impl FnMut(&mut Self, &mut Entry)) {
        let ids: Vec<String> = self.broker.entries.keys().cloned().collect();
        for id in ids {
            self.with_entry(&id, &mut action);
        }
    }

    /// Drops tickets past their expiry; a tombstone lives exactly that long.
    fn prune(&mut self) {
        let now = self.now;
        self.broker
            .entries
            .retain(|_, entry| entry.expires_at > now);
    }

    fn response(entry: &Entry) -> Value {
        let mut body = json!({
            "v": 1,
            "request_id": entry.id,
            "binding": entry.binding,
            "status": entry.status.name(),
            "expires_at": entry.expires_at,
        });
        if entry.granted_by.is_some() {
            body["granted"] = json!("site_writes");
        }
        body
    }

    // --- HTTP requests -----------------------------------------------------

    fn parse_entry(&self, payload: &str) -> Option<Entry> {
        if payload.len() > MAX_PAYLOAD_BYTES {
            return None;
        }
        let parsed = parse_approval(&json!({"payload": payload, "now": self.now})).ok()?;
        let summary = &parsed["summary"];
        if summary["surface"] == "desktop" {
            let application = summary["application"].as_str()?;
            if !self
                .facts
                .applications
                .iter()
                .any(|allowed| allowed == application)
            {
                return None;
            }
        } else if !self.origin_allowed(summary["origin"].as_str()?) {
            return None;
        }
        if let Some(grant) = summary.get("grant")
            && !self.origin_allowed(grant["origin"].as_str()?)
        {
            return None;
        }
        Some(Entry {
            id: parsed["id"].as_str()?.to_owned(),
            server_id: parsed["serverId"].as_str()?.to_owned(),
            epoch: parsed["epoch"].as_str()?.to_owned(),
            binding: parsed["binding"].as_str()?.to_owned(),
            expires_at: parsed["expiresAt"].as_f64()? as i64,
            summary: approval_text::sanitize(summary)?,
            status: Status::Pending,
            generation: self.broker.generation,
            granted_by: None,
        })
    }

    fn create(&mut self, payload: &str) -> Reply {
        let error = |status, message: &str| Reply::new(status, json!({"error": message}));
        let Some(mut entry) = self.parse_entry(payload) else {
            return error(400, "invalid request");
        };
        if self.broker.epoch.as_deref() != Some(entry.epoch.as_str()) || !self.current() {
            return error(409, "stale context");
        }
        self.prune();
        if let Some(prior) = self.broker.entries.get(&entry.id) {
            if prior.binding != entry.binding || prior.server_id != entry.server_id {
                return error(409, "conflict");
            }
            return Reply::new(200, Self::response(prior));
        }
        let entries = &self.broker.entries;
        if !self.broker.server_ids.contains(&entry.server_id)
            && self.broker.server_ids.len() >= MAX_SERVERS
        {
            return error(429, "server limit");
        }
        let pending = |entry: &&Entry| entry.status == Status::Pending;
        if entries.len() >= MAX_ENTRIES
            || entries.values().filter(pending).count() >= MAX_PENDING
            || entries
                .values()
                .filter(pending)
                .filter(|other| other.server_id == entry.server_id)
                .count()
                >= MAX_PENDING_PER_SERVER
        {
            return error(429, "limit");
        }
        // A live grant for this server and destination approves right here,
        // inside the same critical section as the reply.
        let Ok(granted) = self.approve_using_grant(&mut entry) else {
            return error(400, "invalid request");
        };
        if !granted {
            self.after.queue.push(entry.id.clone());
        }
        let body = Self::response(&entry);
        self.broker.server_ids.insert(entry.server_id.clone());
        self.broker.entries.insert(entry.id.clone(), entry);
        Reply::new(201, body)
    }

    fn dispatch(&mut self, request: Request) -> Reply {
        let invalid = || Reply::new(400, json!({"error": "invalid request"}));
        let (id, event) = match request {
            Request::Create { payload } => return self.create(&payload),
            Request::Status { id } => (id, Some(Event::Expire)),
            Request::Consume { id } => (id, Some(Event::Consume)),
            Request::Unsupported { id } => (id, None),
        };
        let reply = self.with_entry(&id, |op, entry| {
            let Some(event) = event else {
                return Reply::new(405, json!({"error": "method not allowed"}));
            };
            let consuming = matches!(event, Event::Consume);
            let Ok(effect) = op.step(entry, event) else {
                return invalid();
            };
            let mut body = Self::response(entry);
            if consuming {
                body["consumed_now"] = json!(effect == Effect::Consumed);
            }
            Reply::new(200, body)
        });
        reply.unwrap_or_else(|| Reply::new(404, json!({"error": "not found"})))
    }

    // --- modal -------------------------------------------------------------

    /// The ticket reached the front of the queue. Returns the modal to show
    /// and how long the ticket still lives, unless it was decided meanwhile.
    fn open_modal(&mut self, id: &str) -> Option<(UiMessage, Cancel, Duration)> {
        let language = self.context.init.language.clone();
        let message = self.with_entry(id, |op, entry| {
            if entry.status != Status::Pending {
                return None;
            }
            let shown = (|| {
                op.step(entry, Event::Expire)?;
                let allowed = op.scope_allowed(entry);
                if op.step(entry, Event::Queue(allowed))? != Effect::ShowDialog {
                    return Ok(None);
                }
                // Queued behind an earlier modal: a grant given there covers
                // this request too, so no second modal is shown.
                if op.approve_using_grant(entry)? {
                    return Ok(None);
                }
                Ok::<_, RuleError>(Some(approval_dialog::message(
                    &entry.summary,
                    &language,
                    &op.facts.owner,
                )))
            })();
            match shown {
                Ok(message) => message.map(|message| (message, entry.expires_at)),
                Err(RuleError) => {
                    op.deny_pending(entry);
                    None
                }
            }
        })??;
        let (message, expires_at) = message;
        let cancel = Cancel::new();
        self.broker.modal = Some(Modal {
            id: id.to_owned(),
            cancel: cancel.clone(),
        });
        let left = Duration::from_millis(u64::try_from(expires_at - self.now).unwrap_or(0));
        Some((message, cancel, left))
    }

    /// The modal was answered, withdrawn or failed.
    fn close_modal(
        &mut self,
        id: &str,
        message: &UiMessage,
        answer: Result<Option<String>, RpcError>,
    ) {
        if self
            .broker
            .modal
            .as_ref()
            .is_some_and(|modal| modal.id == id)
        {
            self.broker.modal = None;
        }
        self.with_entry(id, |op, entry| {
            if entry.status != Status::Pending {
                // Revoked, expired or cancelled while the modal was open.
                return;
            }
            let Ok(picked) = answer else {
                if op.step(entry, Event::Expire).is_err() || entry.status == Status::Pending {
                    op.deny_pending(entry);
                }
                return;
            };
            let choice = approval_dialog::choice(message, picked.as_deref());
            if choice == Choice::Site {
                op.prune_grants();
            }
            if op.step(entry, Event::Modal(choice)).is_err() {
                op.deny_pending(entry);
            }
        });
    }

    // --- revocation --------------------------------------------------------

    /// Everything handed out so far stops working: the token is replaced,
    /// the epoch is forgotten until the next publication, and every live
    /// ticket and grant ends.
    fn revoke(&mut self) {
        self.broker.generation += 1;
        self.broker.token = Token::generate();
        self.broker.server_ids.clear();
        self.each_entry(|op, entry| {
            if entry.status.live() && op.step(entry, Event::Revoke).is_err() {
                entry.status = Status::Invalidated;
            }
        });
        self.prune();
        self.clear_grants();
        self.broker.epoch = None;
    }

    /// Tickets whose origin or application is no longer allowed end, and so
    /// do grants for such an origin, even when nobody revoked.
    fn narrow(&mut self) {
        self.each_entry(|op, entry| {
            if entry.status.live()
                && !op.scope_allowed(entry)
                && op.step(entry, Event::Revoke).is_err()
            {
                entry.status = Status::Invalidated;
            }
        });
        self.prune_grants();
    }

    fn revoke_grant(&mut self, id: &str) -> bool {
        self.prune_grants();
        let Some(grant) = self
            .ledger(json!({"event": "revoke", "id": id}))
            .filter(|grant| !grant.is_null())
        else {
            return false;
        };
        // What the grant approved and nobody consumed yet can no longer be used.
        self.each_entry(|op, entry| {
            if entry.granted_by.is_some()
                && entry.status == Status::Approved
                && op.step(entry, Event::RevokeGrant(id)).is_err()
            {
                entry.status = Status::Invalidated;
            }
        });
        self.context.log.info(format!(
            "site grant revoked (panel): {} for server {} ({} uses)",
            approval_text::visible(grant["origin"].as_str().unwrap_or_default()),
            short(grant["serverId"].as_str().unwrap_or_default()),
            grant["uses"]
        ));
        self.after.grants_changed = true;
        true
    }

    fn grants(&mut self) -> Vec<SiteGrant> {
        self.prune_grants();
        self.grant_records()
            .iter()
            .map(|record| SiteGrant {
                id: record["id"].as_str().unwrap_or_default().to_owned(),
                origin: record["origin"].as_str().unwrap_or_default().to_owned(),
                created_at: record["createdAt"].as_i64().unwrap_or_default(),
                expires_at: record["expiresAt"].as_i64().unwrap_or_default(),
                uses: record["uses"].as_u64().unwrap_or_default(),
            })
            .collect()
    }

    /// How long until the next grant ends, for the timer.
    fn next_grant_expiry(&mut self) -> Option<Duration> {
        let now = self.now;
        self.grant_records()
            .iter()
            .filter_map(|record| record["expiresAt"].as_i64())
            .min()
            .map(|expires_at| Duration::from_millis(u64::try_from(expires_at - now).unwrap_or(0)))
    }
}

/// Runs `action` on the broker under the state lock and performs the
/// follow-up work after the lock is released. `None` before [`start`] and
/// after a failed start.
fn locked<R>(context: &Arc<Context>, action: impl FnOnce(&mut Op<'_>) -> R) -> Option<R> {
    locked_for(context, None, action)
}

/// As [`locked`]; `epoch` evaluates the gate for an epoch that is not
/// published yet.
fn locked_for<R>(
    context: &Arc<Context>,
    epoch: Option<&str>,
    action: impl FnOnce(&mut Op<'_>) -> R,
) -> Option<R> {
    let (result, after, listener) = context.state.with(|host| {
        let now = host.approval.now();
        let active = host
            .approval
            .broker
            .as_ref()
            .and_then(|broker| broker.epoch.clone());
        let facts = match (host.approval.gate.clone(), epoch.or(active.as_deref())) {
            (Some(gate), Some(epoch)) => gate.facts(host, &context.init, epoch),
            _ => Facts::default(),
        };
        let listener = host.approval.grants_changed.clone();
        let broker = host.approval.broker.as_mut()?;
        let mut op = Op {
            broker,
            facts: &facts,
            context,
            now,
            after: After::default(),
        };
        let result = action(&mut op);
        let Op {
            broker, mut after, ..
        } = op;
        // A modal whose ticket is no longer pending is withdrawn.
        if let Some(modal) = &broker.modal
            && broker
                .entries
                .get(&modal.id)
                .is_none_or(|entry| entry.status != Status::Pending)
        {
            after.cancel.push(modal.cancel.clone());
        }
        if after.start_grant_timer {
            after.start_grant_timer = !std::mem::replace(&mut broker.grant_timer, true);
        }
        Some((result, after, listener))
    })?;
    for cancel in after.cancel {
        cancel.cancel();
    }
    for id in after.queue {
        let job = Arc::clone(context);
        context
            .lanes
            .spawn(Lane::ApprovalModal, move || decide(&job, &id));
    }
    if after.start_grant_timer {
        start_grant_timer(context);
    }
    if after.grants_changed
        && !context.stopping.is_cancelled()
        && let Some(listener) = listener
    {
        listener();
    }
    drop(after.listener);
    Some(result)
}

/// Shows the modal for one ticket and applies the answer. Runs on
/// `Lane::ApprovalModal`, so one modal is open at a time.
fn decide(context: &Arc<Context>, id: &str) {
    let Some(Some((message, cancel, left))) = locked(context, |op| op.open_modal(id)) else {
        return;
    };
    // The ticket's expiry withdraws the modal.
    let answered = Cancel::new();
    {
        let (answered, cancel) = (answered.clone(), cancel.clone());
        let _ = thread::Builder::new()
            .name("adl-approval-expiry".into())
            .spawn(move || {
                if !answered.wait(left) {
                    cancel.cancel();
                }
            });
    }
    let answer = context.vscode.ui_message(&message, &cancel);
    answered.cancel();
    locked(context, |op| op.close_modal(id, &message, answer));
}

/// Makes the panel notice the end of a grant. Every use checks the clock
/// itself, so the timer carries no authority.
fn start_grant_timer(context: &Arc<Context>) {
    let weak = Arc::downgrade(context);
    let stopping = context.stopping.clone();
    let _ = thread::Builder::new()
        .name("adl-approval-grants".into())
        .spawn(move || {
            loop {
                let Some(context) = weak.upgrade() else {
                    return;
                };
                let next = locked(&context, |op| {
                    let next = op.next_grant_expiry();
                    if next.is_none() {
                        op.broker.grant_timer = false;
                    }
                    next
                })
                .flatten();
                drop(context);
                let Some(next) = next else {
                    return;
                };
                if stopping.wait(next + Duration::from_millis(50)) {
                    return;
                }
                let Some(context) = weak.upgrade() else {
                    return;
                };
                locked(&context, |op| op.prune_grants());
            }
        });
}

// ---------------------------------------------------------------------------
// The HTTP endpoint
// ---------------------------------------------------------------------------

struct Endpoint(Weak<Context>);

impl Owner for Endpoint {
    fn authorize(&self, token: &[u8]) -> Option<u64> {
        let context = self.0.upgrade()?;
        context.state.with(|host| {
            let broker = host.approval.broker.as_ref()?;
            (!broker.disposed && broker.token.matches(token)).then_some(broker.generation)
        })
    }

    fn handle(&self, generation: u64, request: Request) -> Reply {
        let forbidden = || Reply::new(403, json!({"error": "forbidden"}));
        let Some(context) = self.0.upgrade() else {
            return forbidden();
        };
        locked(&context, |op| {
            // The token may have been replaced since `authorize`.
            if op.broker.disposed || generation != op.broker.generation {
                return forbidden();
            }
            op.dispatch(request)
        })
        .unwrap_or_else(forbidden)
    }

    fn lost(&self) {
        let Some(context) = self.0.upgrade() else {
            return;
        };
        locked(&context, |op| {
            op.after.listener = op.broker.listener.take();
            op.revoke();
        });
        context.log.warn("The local approval broker stopped.");
    }
}

// ---------------------------------------------------------------------------
// Hooks and the interface for the other modules
// ---------------------------------------------------------------------------

/// Creates the token and starts the listener. Must not block.
pub fn start(context: &Arc<Context>) {
    let listener = match approval_host::serve(Arc::new(Endpoint(Arc::downgrade(context)))) {
        Ok(listener) => listener,
        Err(_) => {
            context
                .log
                .warn("The local approval broker is unavailable.");
            return;
        }
    };
    let broker = Broker {
        url: listener.url(),
        listener: Some(listener),
        token: Token::generate(),
        generation: 0,
        epoch: None,
        entries: HashMap::new(),
        server_ids: HashSet::new(),
        ledgers: GrantLedgers::new(),
        ledger: None,
        disposed: false,
        modal: None,
        grant_timer: false,
    };
    // A second start would leave a listener behind; keep the first.
    let unused = context.state.with(|host| match host.approval.broker {
        Some(_) => Some(broker),
        None => {
            host.approval.broker = Some(broker);
            None
        }
    });
    drop(unused);
}

/// Registers the source of [`Facts`]. Until then nothing is published.
pub fn set_gate(context: &Arc<Context>, gate: Arc<dyn Gate>) {
    context.state.with(|host| host.approval.gate = Some(gate));
}

/// `listener` is called, outside the state lock and on any thread, after a
/// grant was created, used or ended. It must not wait for the shim.
pub fn on_grants_changed(context: &Arc<Context>, listener: impl Fn() + Send + Sync + 'static) {
    context
        .state
        .with(|host| host.approval.grants_changed = Some(Arc::new(listener)));
}

/// The credentials for a definition published under `epoch`, or `None` when
/// the approval host must not be offered (no gate, the gate says the context
/// is not current, which includes the host-target conflict, or no listener).
///
/// Publishing and revoking exclude each other: a result returned before a
/// [`revoke`] is dead after it, and a result returned after it carries the
/// new token. Publishing a different epoch than the last one revokes first.
pub fn credentials(context: &Arc<Context>, epoch: &str) -> Option<Credentials> {
    // The ticket and grant rules only know UUID epochs.
    let well_formed = epoch.len() == 36
        && epoch
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        && Uuid::parse_str(epoch).is_ok();
    if !well_formed {
        return None;
    }
    locked_for(context, Some(epoch), |op| {
        if op.broker.disposed || op.broker.listener.is_none() || !op.facts.current {
            return None;
        }
        if op
            .broker
            .epoch
            .as_deref()
            .is_some_and(|published| published != epoch)
        {
            op.revoke();
        }
        op.broker.epoch = Some(epoch.to_owned());
        Some(Credentials {
            url: op.broker.url.clone(),
            token: op.broker.token.expose().to_owned(),
            epoch: epoch.to_owned(),
        })
    })
    .flatten()
}

/// Credentials are published and still current (`nativeApprovalAvailable`).
pub fn available(context: &Arc<Context>) -> bool {
    locked(context, |op| {
        !op.broker.disposed && op.broker.listener.is_some() && op.current()
    })
    .unwrap_or(false)
}

/// The live standing grants of this window, oldest first. The panel lists
/// them; it can revoke them but never create or widen one.
pub fn grants(context: &Arc<Context>) -> Vec<SiteGrant> {
    locked(context, |op| op.grants()).unwrap_or_default()
}

/// Explicit revoke from the panel: the grant ends, and what it approved that
/// nobody consumed yet can no longer be used. False for an unknown id.
pub fn revoke_grant(context: &Arc<Context>, id: &str) -> bool {
    locked(context, |op| op.revoke_grant(id)).unwrap_or(false)
}

/// Called for every `host.changed`, after `policy`.
///
/// `policy` revokes for the settings it knows to matter. Independently of
/// that, a folder or trust change always revokes here, and after a settings
/// change the broker re-reads the gate: it revokes when the context is no
/// longer current, and otherwise ends the tickets and grants whose origin or
/// application is no longer allowed.
pub fn host_changed(context: &Arc<Context>, change: &HostChange) {
    match change.cause {
        Cause::Folders => revoke(context, Revocation::Folders),
        Cause::Trust => revoke(context, Revocation::Trust),
        Cause::Config => {
            locked(context, |op| {
                if op.broker.epoch.is_some() && !op.facts.current {
                    op.revoke();
                } else {
                    op.narrow();
                }
            });
        }
    }
}

/// Invalidates every ticket, grant and published credential, rotates the
/// token and withdraws open modals. Complete when it returns. Callable from
/// any thread including hooks, but not inside `Shared::with`; does not wait
/// for the shim.
pub fn revoke(context: &Arc<Context>, _cause: Revocation) {
    locked(context, |op| op.revoke());
}

/// Revokes with `Revocation::Shutdown` and stops the listener and timers.
pub fn shutdown(context: &Arc<Context>) {
    locked(context, |op| {
        op.broker.disposed = true;
        op.revoke();
        if let Some(handle) = op.broker.ledger.take() {
            let _ = op
                .broker
                .ledgers
                .apply(&json!({"handle": handle, "event": "close"}));
        }
        op.after.listener = op.broker.listener.take();
    });
}

// ---------------------------------------------------------------------------
// Test probe
// ---------------------------------------------------------------------------

/// A gate that reads the snapshot directly. It serves the `$/probe` request
/// (`ADL_EXTENSION_HOST_PROBE=1`) and this module's tests, where the real
/// gate of `settings` and `policy` is not involved. It applies the real
/// host-target rule (`launch::conflict`).
#[derive(Default)]
struct ProbeGate {
    /// Stands for the emergency stop of `control`.
    stopped: AtomicBool,
}

impl ProbeGate {
    /// The operation target could press the approval modal itself.
    fn conflict(host: &Host, init: &Init) -> bool {
        let setting = |key: &str| host.snapshot.config.get(key).map(|entry| &entry.value);
        let text = |key: &str| {
            setting(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let (app_id, app_path) = (text("desktopAppId"), text("desktopAppPath"));
        let base = |path: &str| {
            Path::new(&path.replace('\\', "/"))
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let mut request = json!({
            "allowAllOperations": false,
            "allowAllApplications": setting("allowAllApplications") == Some(&json!(true)),
            "operationMode": "ask",
            "appId": app_id,
            "appPath": app_path,
            "remote": init.remote_name.as_deref().is_some_and(|name| !name.is_empty()),
        });
        let verdict = |request: &Value| launch_conflict(request).ok();
        let Some(first) = verdict(&request) else {
            return true;
        };
        if first["probe"] != true {
            return first["message"].is_string();
        }
        request["paths"] = json!({
            "hostExe": init.exec_path,
            "targetExe": app_path,
            "hostBundle": null,
            "targetBundle": null,
            "hostBaseName": base(&init.exec_path),
            "targetBaseName": base(&app_path),
        });
        verdict(&request).is_none_or(|second| second["message"].is_string())
    }
}

impl Gate for ProbeGate {
    fn facts(&self, host: &Host, init: &Init, _epoch: &str) -> Facts {
        let setting = |key: &str| host.snapshot.config.get(key).map(|entry| &entry.value);
        let owner = host
            .snapshot
            .folders
            .iter()
            .map(|folder| folder.uri.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let origins = setting("browserOrigins")
            .and_then(Value::as_array)
            .map(|origins| {
                origins
                    .iter()
                    .filter_map(|origin| origin.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let application = setting("desktopAppId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty());
        Facts {
            current: host.snapshot.trusted
                && !owner.is_empty()
                && setting("enabled") != Some(&json!(false))
                && !self.stopped.load(Ordering::Acquire)
                && !Self::conflict(host, init),
            owner,
            origins,
            all_origins: setting("allowAllBrowserOrigins") == Some(&json!(true)),
            applications: application.map(str::to_owned).into_iter().collect(),
        }
    }
}

fn probe_gate(context: &Arc<Context>) -> Arc<ProbeGate> {
    context.state.with(|host| {
        let gate = host.approval.probe.get_or_insert_with(Arc::default).clone();
        host.approval.gate = Some(gate.clone());
        gate
    })
}

/// `$/probe` with `op: "approval"`: lets a test on the real binary stand in
/// for `provider` (publish), `policy` and `control` (revoke, stop) and the
/// panel (list and revoke grants). None of these approves anything.
pub fn probe(context: &Arc<Context>, params: &Value) -> Result<Value, RpcError> {
    let gate = probe_gate(context);
    match params["do"].as_str() {
        Some("publish") => {
            let epoch = params["epoch"]
                .as_str()
                .ok_or_else(RpcError::invalid_params)?;
            Ok(match credentials(context, epoch) {
                Some(found) => {
                    json!({"url": found.url, "token": found.token, "epoch": found.epoch})
                }
                None => Value::Null,
            })
        }
        Some("revoke") => {
            let cause = match params["cause"].as_str() {
                Some("config") => Revocation::Config,
                Some("folders") => Revocation::Folders,
                Some("trust") => Revocation::Trust,
                Some("emergencyStop") => Revocation::EmergencyStop,
                Some("hostConflict") => Revocation::HostConflict,
                Some("restart") => Revocation::Restart,
                Some("shutdown") => Revocation::Shutdown,
                _ => return Err(RpcError::invalid_params()),
            };
            revoke(context, cause);
            Ok(Value::Null)
        }
        Some("stop") => {
            let stopped = params["stopped"]
                .as_bool()
                .ok_or_else(RpcError::invalid_params)?;
            gate.stopped.store(stopped, Ordering::Release);
            Ok(Value::Null)
        }
        Some("available") => Ok(json!(available(context))),
        Some("grants") => Ok(json!(
            grants(context)
                .iter()
                .map(SiteGrant::to_json)
                .collect::<Vec<_>>()
        )),
        Some("revokeGrant") => {
            let id = params["id"].as_str().ok_or_else(RpcError::invalid_params)?;
            Ok(json!(revoke_grant(context, id)))
        }
        _ => Err(RpcError::invalid_params()),
    }
}

#[cfg(test)]
mod tests;
