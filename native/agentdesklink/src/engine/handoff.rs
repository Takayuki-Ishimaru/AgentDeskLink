use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use adl_chromium_driver::{BrowserLaunchMode, HandoffControl};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    APPROVAL_DENIED, ApprovalOutcome, Backend, CANCELLED, CONTROL_NOT_GRANTED, DENIED, Engine,
    Failure, INTERNAL, LIMIT, MAX_SAFE_REVISION, Pending, PendingAction, STALE, Session,
    SessionRef, Status, TARGET, ToolReply, UNSUPPORTED, content, decode, failure_value, new_ticket,
};

const MAX_DURATION: Duration = Duration::from_secs(120);
const WORKER_YIELD: Duration = Duration::from_millis(10);

pub(super) struct Grant {
    cancelled: Arc<AtomicBool>,
    until: Instant,
    expires_at: u64,
}

#[derive(Default)]
pub(super) struct Barrier {
    generation: u64,
    grant: Option<Arc<Grant>>,
}

impl Barrier {
    pub(super) fn revoke(&mut self) {
        self.generation = self.generation.saturating_add(1);
        if let Some(grant) = self.grant.take() {
            grant.revoke();
        }
    }
}

impl Grant {
    fn live(&self) -> bool {
        !self.cancelled.load(Ordering::Acquire) && Instant::now() < self.until
    }

    pub(super) fn revoke(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    session_id: String,
    command: Command,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Command {
    Pause,
    Resume,
}

enum Response {
    Pending(uuid::Uuid),
    Applied(Value),
}

impl Engine {
    pub(super) fn handoff_supported(&self) -> bool {
        self.config.browser_launch_mode == BrowserLaunchMode::Visible
            && self.config.javascript
            && self.config.forms
            && self.config.broker.is_some()
    }

    pub(super) fn revoke_handoff(&self, id: &str) {
        if let Ok(mut grants) = self.handoff_grants.lock()
            && let Some(barrier) = grants.get_mut(id)
        {
            barrier.revoke();
        }
    }

    pub(super) fn remove_handoff(&self, id: &str) {
        if let Ok(mut grants) = self.handoff_grants.lock()
            && let Some(mut barrier) = grants.remove(id)
        {
            barrier.revoke();
        }
    }

    pub(super) fn handoff_tool(self: &Arc<Self>, args: Value, cancelled: &AtomicBool) -> ToolReply {
        let response = decode(args).and_then(|input| self.handoff(input, cancelled));
        match response {
            Ok(Response::Pending(id)) => {
                let mut value = failure_value(CONTROL_NOT_GRANTED);
                value["request_id"] = json!(id);
                json!({"content":[{"type":"text","text":value.to_string()}],"isError":true}).into()
            }
            Ok(Response::Applied(value)) => content(Ok(value)).into(),
            Err(error) => content(Err(error)).into(),
        }
    }

    fn handoff(
        self: &Arc<Self>,
        input: Input,
        cancelled: &AtomicBool,
    ) -> Result<Response, Failure> {
        // Revoke before waiting for a session lock the CDP worker could be holding
        // during a network request. Its transport checks this gate again before send.
        if matches!(input.command, Command::Resume) {
            self.revoke_handoff(&input.session_id);
        }
        self.check(cancelled)?;
        if !self.handoff_supported() {
            return Err(UNSUPPORTED);
        }
        let reference = self.session(&input.session_id)?;
        let generation = self
            .handoff_grants
            .lock()
            .map_err(|_| INTERNAL)?
            .get(&input.session_id)
            .ok_or(UNSUPPORTED)?
            .generation;
        let mut session = self.lock_for_handoff(&reference, cancelled)?;
        if !matches!(session.backend, Backend::Browser { .. }) {
            return Err(UNSUPPORTED);
        }
        if session.revision >= MAX_SAFE_REVISION {
            return Err(LIMIT);
        }
        if matches!(input.command, Command::Resume) {
            return self.resume_handoff(&mut session, cancelled);
        }
        if session.handoff.is_some() {
            return Err(DENIED);
        }
        self.pause_handoff(&reference, &mut session, generation, cancelled)
    }

    fn pause_handoff(
        self: &Arc<Self>,
        reference: &SessionRef,
        session: &mut Session,
        generation: u64,
        cancelled: &AtomicBool,
    ) -> Result<Response, Failure> {
        let broker = self.config.broker.as_ref().ok_or(DENIED)?;
        let display_origin = match &session.backend {
            Backend::Browser { origin, .. } => origin.clone(),
            Backend::Desktop(_) => return Err(UNSUPPORTED),
        };
        let binding = manual_driver(session)?
            .handoff_binding(cancelled)
            .map_err(|error| self.browser_failure(error, cancelled))?;
        let Some(pending) = &session.pending else {
            let revision = session.revision;
            self.prepare_check(session, revision)?;
            let ticket = new_ticket(&session.id, revision, &binding);
            let id = ticket.id;
            let summary = json!({
                "action":"handoff","surface":"browser","target":display_origin,"origin":display_origin,
                "risk":"consequential","role":"browser",
                "name":"Manual browsing: temporary same-origin network access",
                "details":[
                    "Automation stays paused. Site scripts may send, change or delete before any human click.",
                    "Same-origin access expires on resume or at the end of the approved interval, at most 120 seconds."
                ]
            });
            self.store_pending(
                session,
                Pending::new(
                    &self.tasks,
                    ticket,
                    PendingAction::Handoff { binding, revision },
                ),
                summary.clone(),
                summary,
                cancelled,
            )?;
            return Ok(Response::Pending(id));
        };
        let PendingAction::Handoff {
            binding: requested,
            revision,
        } = &pending.action
        else {
            return Err(CONTROL_NOT_GRANTED);
        };
        if *requested != binding || *revision != session.revision || !pending.ticket.live() {
            self.invalidate_pending(session, STALE);
            return Err(STALE);
        }
        if pending.watch.is_withdrawn() {
            self.invalidate_pending(session, CANCELLED);
            return Err(CANCELLED);
        }
        let decision = broker.status(&pending.ticket).map_err(|_| DENIED)?;
        self.check(cancelled)?;
        match decision.status {
            Status::Pending => return Ok(Response::Pending(pending.ticket.id)),
            Status::Denied => {
                self.invalidate_pending(session, APPROVAL_DENIED);
                return Err(APPROVAL_DENIED);
            }
            Status::Approved if decision.grant.is_none() && pending.watch.claim() => {}
            _ => {
                self.invalidate_pending(session, STALE);
                return Err(STALE);
            }
        }
        if broker.consume(&pending.ticket, decision).is_err() {
            self.invalidate_pending(session, DENIED);
            return Err(DENIED);
        }
        let until = pending.ticket.deadline().min(Instant::now() + MAX_DURATION);
        let expires_at = pending.ticket.expires_at;
        let id = pending.ticket.id;
        let grant = Arc::new(Grant {
            cancelled: Arc::new(AtomicBool::new(false)),
            until,
            expires_at,
        });
        let result = self.start_handoff(
            reference,
            session,
            binding,
            generation,
            Arc::clone(&grant),
            cancelled,
        );
        session.pending.take();
        self.finish_approval(
            id,
            session.revision,
            if result.is_ok() {
                ApprovalOutcome::Consumed(None)
            } else {
                ApprovalOutcome::Invalidated
            },
        );
        self.tasks
            .resolve_confirmation(&id.to_string(), result.clone().map_err(failure_value));
        result.map(Response::Applied)
    }

    fn start_handoff(
        self: &Arc<Self>,
        reference: &SessionRef,
        session: &mut Session,
        binding: [u8; 32],
        generation: u64,
        grant: Arc<Grant>,
        cancelled: &AtomicBool,
    ) -> Result<Value, Failure> {
        self.check(cancelled)?;
        if !grant.live() {
            return Err(STALE);
        }
        // Keep the grant in a separate lock so resume, close and shutdown never
        // need to wait for the browser worker before revoking its network permit.
        {
            let mut grants = self.handoff_grants.lock().map_err(|_| INTERNAL)?;
            let barrier = grants.get_mut(&session.id).ok_or(CANCELLED)?;
            if generation != barrier.generation {
                return Err(CANCELLED);
            }
            barrier.grant = Some(Arc::clone(&grant));
        }
        let engine = Arc::downgrade(self);
        let lease = Arc::clone(&session.lease);
        let control = HandoffControl::new(grant.until, Arc::clone(&grant.cancelled), move || {
            lease.live(Instant::now())
                && engine
                    .upgrade()
                    .is_some_and(|engine| engine.check(&AtomicBool::new(false)).is_ok())
        })
        .map_err(|error| self.browser_failure(error, cancelled));
        let control = match control {
            Ok(control) => control,
            Err(error) => {
                self.revoke_handoff(&session.id);
                return Err(error);
            }
        };
        let start = manual_driver(session)?.begin_handoff(&binding, control, cancelled);
        if start.is_err() || self.check(cancelled).is_err() || !grant.live() {
            self.revoke_handoff(&session.id);
            manual_driver(session)?.abort_unstarted_handoff();
            return start
                .map_err(|error| self.browser_failure(error, cancelled))
                .and(Err(CANCELLED));
        }
        session.handoff = Some(Arc::clone(&grant));
        invalidate_observation(session);
        self.visuals.drop_session(&session.id);
        let engine = Arc::downgrade(self);
        let reference = Arc::downgrade(reference);
        let lease = Arc::clone(&session.lease);
        let worker_gate = Arc::clone(&grant);
        let worker = thread::Builder::new()
            .name("adl-manual-browser".into())
            .spawn(move || {
                while worker_gate.live() && lease.live(Instant::now()) {
                    let (Some(engine), Some(reference)) = (engine.upgrade(), reference.upgrade())
                    else {
                        break;
                    };
                    let allowed = || {
                        worker_gate.live()
                            && lease.live(Instant::now())
                            && engine.check(&worker_gate.cancelled).is_ok()
                    };
                    if !allowed() {
                        break;
                    }
                    if let Ok(mut session) = reference.try_lock() {
                        if !session
                            .handoff
                            .as_ref()
                            .is_some_and(|grant| Arc::ptr_eq(grant, &worker_gate))
                        {
                            break;
                        }
                        let Ok(driver) = manual_driver(&mut session) else {
                            break;
                        };
                        if driver.pump_handoff().is_err() {
                            break;
                        }
                    }
                    thread::sleep(WORKER_YIELD);
                }
                worker_gate.revoke();
            });
        let started = worker
            .map(|_| ())
            .map_err(|_| INTERNAL)
            .and_then(|()| self.check(cancelled));
        if let Err(error) = started {
            self.revoke_handoff(&session.id);
            session.handoff = None;
            manual_driver(session)?.abort_unstarted_handoff();
            return Err(error);
        }
        Ok(handoff_state(session, Some(&grant)))
    }

    fn resume_handoff(
        &self,
        session: &mut Session,
        cancelled: &AtomicBool,
    ) -> Result<Response, Failure> {
        self.revoke_handoff(&session.id);
        if let Some(grant) = &session.handoff {
            grant.revoke();
        }
        self.invalidate_pending(session, STALE);
        let resumed = manual_driver(session)?.end_handoff(cancelled);
        session.handoff = None;
        invalidate_observation(session);
        self.visuals.drop_session(&session.id);
        if let Err(error) = resumed {
            session.lease.revoke();
            return Err(self.browser_failure(error, cancelled));
        }
        self.check(cancelled)?;
        Ok(Response::Applied(handoff_state(session, None)))
    }
}

pub(super) fn manual_driver(
    session: &mut Session,
) -> Result<&mut adl_chromium_driver::Chromium, Failure> {
    match &mut session.backend {
        Backend::Browser { driver, .. } => Ok(driver),
        Backend::Desktop(_) => Err(TARGET),
    }
}

fn invalidate_observation(session: &mut Session) {
    session.revision += 1;
    session.semantic_ids.clear();
    session.observation_cursor = None;
    session.observation_history = Default::default();
}

fn handoff_state(session: &Session, grant: Option<&Grant>) -> Value {
    let paused = grant.is_some();
    let mut reply = json!({"ok":true,"session_id":session.id,"revision":session.revision,"paused":paused,
    "instructions":if paused {
        "Use the visible browser to finish the approved manual step. Resume afterward and observe again."
    } else {
        "Observe again and use the new revision before acting."
    }});
    if let Some(grant) = grant
        && let Some(expires) = DateTime::<Utc>::from_timestamp_millis(grant.expires_at as i64)
    {
        reply["manual_network_expires_at"] =
            json!(expires.to_rfc3339_opts(SecondsFormat::Millis, true));
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revoke_disarms_existing_grant_and_invalidates_an_in_flight_reservation() {
        let mut barrier = Barrier::default();
        let original = barrier.generation;
        let grant = Arc::new(Grant {
            cancelled: Arc::new(AtomicBool::new(false)),
            until: Instant::now() + MAX_DURATION,
            expires_at: 0,
        });
        barrier.grant = Some(Arc::clone(&grant));
        assert!(grant.live());
        barrier.revoke();
        assert_ne!(barrier.generation, original);
        assert!(barrier.grant.is_none());
        assert!(!grant.live());
    }
}
