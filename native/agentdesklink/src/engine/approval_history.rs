use crate::approval::Ticket;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};
use uuid::Uuid;

const OBSERVATION_GRACE: Duration = Duration::from_secs(30);
const MAX_RECEIPTS: usize = 128;

pub(super) enum Outcome {
    Consumed(Option<u64>),
    SiteGrant(u64),
    Denied,
    Expired,
    Invalidated,
    Uncertain,
}

#[derive(Clone)]
pub(super) struct Request {
    pub id: Uuid,
    pub session_id: String,
    revision: u64,
    expires_at: u64,
    deadline: Instant,
}

impl Request {
    pub fn row(&self, status: &str) -> Value {
        json!({"request_id":self.id,"status":status,"revision":self.revision,"expires_at":self.expires_at})
    }
}

struct Receipt {
    request: Request,
    outcome: Outcome,
}

impl Receipt {
    fn live(&self, now: Instant) -> bool {
        now < self.request.deadline + OBSERVATION_GRACE
    }

    fn row(&self) -> Value {
        let status = match self.outcome {
            Outcome::Consumed(_) | Outcome::SiteGrant(_) => "consumed",
            Outcome::Denied => "denied",
            Outcome::Expired => "expired",
            Outcome::Invalidated | Outcome::Uncertain => "invalidated",
        };
        let mut row = self.request.row(status);
        if let Outcome::Consumed(Some(response)) | Outcome::SiteGrant(response) = self.outcome {
            row["sent"] = json!(true);
            row["response_status"] = json!(response);
        } else if matches!(self.outcome, Outcome::Uncertain) {
            row["may_have_executed"] = json!(true);
        }
        if matches!(self.outcome, Outcome::SiteGrant(_)) {
            row["granted"] = json!("site_writes");
        }
        row
    }
}

#[derive(Default)]
pub(super) struct History {
    active: BTreeMap<Uuid, Request>,
    ended: VecDeque<Receipt>,
}

impl History {
    pub fn track(&mut self, ticket: &Ticket, session_id: &str, revision: u64) {
        self.active.insert(
            ticket.id,
            Request {
                id: ticket.id,
                session_id: session_id.to_owned(),
                revision,
                expires_at: ticket.expires_at,
                deadline: ticket.deadline(),
            },
        );
    }

    pub fn finish(&mut self, id: Uuid, revision: u64, outcome: Outcome) {
        let Some(mut request) = self.active.remove(&id) else {
            return;
        };
        request.revision = revision;
        let receipt = Receipt { request, outcome };
        let now = Instant::now();
        self.ended.retain(|entry| entry.live(now));
        if receipt.live(now) {
            if self.ended.len() == MAX_RECEIPTS {
                self.ended.pop_front();
            }
            self.ended.push_back(receipt);
        }
    }

    pub fn active(&self, id: Option<Uuid>, session: Option<&str>) -> Vec<Request> {
        let now = Instant::now();
        self.active
            .values()
            .filter(|entry| now < entry.deadline + OBSERVATION_GRACE)
            .filter(|entry| id.is_none_or(|id| entry.id == id))
            .filter(|entry| session.is_none_or(|session| entry.session_id == session))
            .cloned()
            .collect()
    }

    pub fn receipt(&self, id: Uuid, session: Option<&str>) -> Option<Value> {
        let now = Instant::now();
        self.ended
            .iter()
            .find(|entry| {
                entry.request.id == id
                    && session.is_none_or(|session| entry.request.session_id == session)
                    && entry.live(now)
            })
            .map(Receipt::row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        engine::{CANCELLED, Engine, INVALID},
    };
    use std::sync::atomic::AtomicBool;

    fn ticket(history: &mut History, session: &str) -> Ticket {
        let ticket = Ticket::new("fixture".to_owned());
        history.track(&ticket, session, 1);
        ticket
    }

    #[test]
    fn approval_history_scopes_active_and_ended_ids() {
        let mut history = History::default();
        let id = ticket(&mut history, "session-a").id;
        assert!(history.active(Some(id), Some("session-b")).is_empty());
        assert_eq!(history.active(Some(id), Some("session-a")).len(), 1);
        history.finish(id, 2, Outcome::Consumed(Some(204)));
        assert!(history.active(None, None).is_empty());
        assert!(history.receipt(id, Some("session-b")).is_none());
        let row = history.receipt(id, Some("session-a")).unwrap();
        assert_eq!(row["status"], "consumed");
        assert_eq!(row["revision"], 2);
        assert_eq!(row["sent"], true);
        assert_eq!(row["response_status"], 204);
        assert!(row.get("session_id").is_none());
    }

    #[test]
    fn approval_history_reports_uncertainty_without_a_send_claim() {
        let mut history = History::default();
        let id = ticket(&mut history, "session-a").id;
        history.finish(id, 1, Outcome::Uncertain);
        history.finish(id, 2, Outcome::Consumed(Some(204)));
        let row = history.receipt(id, None).unwrap();
        assert_eq!(row["status"], "invalidated");
        assert_eq!(row["may_have_executed"], true);
        assert!(row.get("sent").is_none());
        assert!(row.get("response_status").is_none());
    }

    #[test]
    fn approval_history_expires_and_caps_receipts() {
        let mut history = History::default();
        let expired = ticket(&mut history, "session-a").id;
        history.active.get_mut(&expired).unwrap().deadline =
            Instant::now() - OBSERVATION_GRACE - Duration::from_secs(1);
        history.finish(expired, 1, Outcome::Expired);
        assert!(history.receipt(expired, None).is_none());
        let oldest = ticket(&mut history, "session-a").id;
        history.finish(oldest, 1, Outcome::Expired);
        assert_eq!(history.receipt(oldest, None).unwrap()["status"], "expired");
        for _ in 0..MAX_RECEIPTS {
            let id = ticket(&mut history, "session-a").id;
            history.finish(id, 1, Outcome::Denied);
        }
        assert_eq!(history.ended.len(), MAX_RECEIPTS);
        assert!(history.receipt(oldest, None).is_none());
    }

    #[test]
    fn approval_history_rejects_invalid_ids_and_describes_its_filters() {
        let mut config = Config::load(&[]).unwrap();
        config.forms = true;
        let engine = Engine::new(config);
        let cancelled = AtomicBool::new(false);
        let tool = engine
            .tools()
            .into_iter()
            .find(|tool| tool["name"] == "adl_approvals")
            .unwrap();
        assert_eq!(
            tool["inputSchema"]["properties"]["request_id"]["format"],
            "uuid"
        );
        assert_eq!(tool["inputSchema"]["required"], json!([]));
        for query in [
            json!({"request_id":"malformed"}),
            json!({"session_id":null}),
            json!({"request_id":null}),
            json!({"extra":true}),
            json!({"wait_ms":30_001}),
        ] {
            let error = engine
                .dispatch("adl_approvals", query, &cancelled)
                .unwrap_err();
            assert_eq!(error.0, INVALID.0);
        }
        engine.stop();
    }

    #[test]
    fn approval_history_unknown_id_returns_immediately_even_with_a_wait() {
        let engine = Engine::new(Config::load(&[]).unwrap());
        let cancelled = AtomicBool::new(false);
        let result = engine
            .dispatch(
                "adl_approvals",
                json!({"request_id":Uuid::new_v4(),
            "session_id":"another-session","wait_ms":30000}),
                &cancelled,
            )
            .unwrap();
        assert_eq!(result, json!({"ok":true,"requests":[],"waited_ms":0}));
        engine.stop();
    }

    #[test]
    fn approval_history_stop_drops_receipts_and_rejects_late_completion() {
        let engine = Engine::new(Config::load(&[]).unwrap());
        let cancelled = AtomicBool::new(false);
        let (completed, in_flight) = {
            let mut history = engine.approval_history.lock().unwrap();
            let completed = ticket(&mut history, "session-a").id;
            let in_flight = ticket(&mut history, "session-a").id;
            history.finish(completed, 1, Outcome::Denied);
            (completed, in_flight)
        };
        engine.stop();
        engine.finish_approval(in_flight, 2, Outcome::Consumed(Some(200)));
        let history = engine.approval_history.lock().unwrap();
        assert!(history.receipt(completed, None).is_none());
        assert!(history.receipt(in_flight, None).is_none());
        drop(history);
        let error = engine
            .dispatch("adl_approvals", json!({}), &cancelled)
            .unwrap_err();
        assert_eq!(error.0, CANCELLED.0);
    }

    #[test]
    fn approval_history_busy_dispatch_can_cross_expiry_without_a_false_terminal_status() {
        use crate::{
            desktop::DesktopSession,
            engine::{Backend, Permit},
        };
        use std::sync::Arc;

        let engine = Engine::new(Config::load(&[]).unwrap());
        let cancelled = AtomicBool::new(false);
        let permit = Permit::reserve(&engine.reserved, engine.config.limits.max_sessions).unwrap();
        let session = engine
            .insert(
                Backend::Desktop(DesktopSession::capture_fixture(Arc::new(AtomicBool::new(
                    true,
                )))),
                "fixture".to_owned(),
                permit,
                &cancelled,
            )
            .unwrap();
        let reference = engine.session(&session).unwrap();
        let dispatching = reference.lock().unwrap();
        let id = {
            let mut history = engine.approval_history.lock().unwrap();
            let id = ticket(&mut history, &session).id;
            history.active.get_mut(&id).unwrap().deadline = Instant::now() - Duration::from_secs(1);
            id
        };
        let query = json!({"request_id":id,"session_id":session});
        let active = engine
            .dispatch("adl_approvals", query.clone(), &cancelled)
            .unwrap();
        assert_eq!(active["requests"][0]["status"], "pending");
        engine.finish_approval(id, 2, Outcome::Consumed(Some(200)));
        let settled = engine.dispatch("adl_approvals", query, &cancelled).unwrap();
        assert_eq!(settled["requests"][0]["sent"], true);
        drop(dispatching);
        engine.stop();
    }
}
