//! A bounded native worker for the existing batch state machine.

use crate::task::{self, Cancel, Event, Instruction, Plan, State, Status};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub const MAX_STEPS: usize = 20;
pub const MAX_WORKERS: usize = 8;
pub const MAX_RETAINED: usize = 128;
const MAX_REVISION: u64 = 9_007_199_254_740_991;
const DEFAULT_TTL_MS: i64 = 300_000;
const UNCLAIMED: u8 = 0;
const CLAIMED: u8 = 1;
const WITHDRAWN: u8 = 2;
const AWAITING_ATTACHMENT: u8 = 3;

pub enum StepOutcome {
    Ok {
        revision: u64,
        data: Value,
    },
    Failure {
        data: Value,
    },
    Blocked {
        confirmation_id: String,
        data: Value,
        watch: ConfirmationWatch,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepState {
    Ok,
    Failed,
    Blocked,
    NotExecuted,
}

#[derive(Clone, Debug)]
pub struct StepResult {
    pub step_index: usize,
    pub session: usize,
    pub state: StepState,
    pub data: Value,
}

#[derive(Debug)]
pub struct TaskSnapshot {
    pub status: Status,
    pub steps: Vec<StepResult>,
    pub pending_request_id: Option<String>,
    pub next_step_index: Option<usize>,
    pub cancel: Option<Cancel>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
    InvalidId,
    InvalidPlan,
    DuplicateId,
    Full,
    Stopped,
}

#[derive(Default)]
struct Registry {
    stopped: bool,
    entries: BTreeMap<String, Arc<Entry>>,
}

struct Entry {
    cancelled: AtomicBool,
    record: Mutex<Record>,
}

struct Record {
    state: State,
    steps: Vec<StepResult>,
    pending: Option<(ConfirmationWatch, usize)>,
    next_step_index: Option<usize>,
    finished_at: Option<Instant>,
}

impl Record {
    fn advance(&mut self, event: Event) {
        let transition = task::transition(self.state.clone(), event).expect("valid task state");
        self.state = transition.state;
        self.next_step_index = transition.next_step_index;
    }

    fn finish(&mut self, event: Event) {
        self.advance(event);
        self.finished_at = Some(Instant::now());
    }

    fn snapshot(&self, cancel: Option<Cancel>) -> TaskSnapshot {
        TaskSnapshot {
            status: self.state.status(),
            steps: self.steps.clone(),
            pending_request_id: self.pending.as_ref().map(|(watch, _)| watch.0.id.clone()),
            next_step_index: self.next_step_index,
            cancel,
        }
    }
}

impl Entry {
    fn cancel(&self, now: i64) -> Option<Cancel> {
        let mut record = self.record.lock().unwrap();
        self.cancel_locked(&mut record, now)
    }

    fn cancel_locked(&self, record: &mut Record, now: i64) -> Option<Cancel> {
        match record.state.status() {
            Status::Queued | Status::Running => {
                self.cancelled.store(true, Ordering::Release);
                Some(Cancel::Controller)
            }
            Status::BlockedOnApproval | Status::ReadyToResume
                if record
                    .pending
                    .as_ref()
                    .is_none_or(|(watch, _)| watch.withdraw()) =>
            {
                record.pending = None;
                record.finish(Event::CancelApproval { now });
                Some(Cancel::Approval)
            }
            _ => None,
        }
    }
}

#[derive(Clone)]
pub struct ConfirmationWatch(Arc<Confirmation>);

struct Confirmation {
    id: String,
    started: Instant,
    authority: AtomicU8,
    state: Mutex<ConfirmationState>,
}

#[derive(Default)]
struct ConfirmationState {
    outcome: Option<Result<Value, Value>>,
    waiting: Vec<Weak<Entry>>,
}

fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis().min(i64::MAX as u128) as i64
}

impl ConfirmationWatch {
    /// A batch-created confirmation cannot dispatch until its originating step
    /// enters the blocked state and its cancellation has been accounted for.
    pub fn defer_until_attached(&self) -> bool {
        self.0
            .authority
            .compare_exchange(
                UNCLAIMED,
                AWAITING_ATTACHMENT,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub fn is_waiting_for_attachment(&self) -> bool {
        self.0.authority.load(Ordering::Acquire) == AWAITING_ATTACHMENT
    }

    /// The session may dispatch only after atomically claiming this exact confirmation.
    pub fn claim(&self) -> bool {
        self.0
            .authority
            .compare_exchange(UNCLAIMED, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn is_withdrawn(&self) -> bool {
        self.0.authority.load(Ordering::Acquire) == WITHDRAWN
    }

    fn withdraw(&self) -> bool {
        let mut state = self.0.authority.load(Ordering::Acquire);
        while matches!(state, UNCLAIMED | AWAITING_ATTACHMENT) {
            match self.0.authority.compare_exchange_weak(
                state,
                WITHDRAWN,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(current) => state = current,
            }
        }
        state == WITHDRAWN
    }

    fn finish(
        record: &mut Record,
        index: usize,
        outcome: &Result<Value, Value>,
        now: i64,
        cancel_remaining: bool,
    ) {
        let step = &mut record.steps[index];
        step.state = if outcome.is_ok() {
            StepState::Ok
        } else {
            StepState::Failed
        };
        step.data = match outcome {
            Ok(data) | Err(data) => data.clone(),
        };
        record.pending = None;
        record.finish(Event::Approval {
            sent: outcome.is_ok(),
            now,
        });
        if cancel_remaining && record.state.status() == Status::ReadyToResume {
            record.finish(Event::CancelApproval { now });
        }
    }

    fn block(self, entry: &Arc<Entry>, index: usize, data: Value) {
        let mut state = self.0.state.lock().unwrap();
        let mut record = entry.record.lock().unwrap();
        let step = &mut record.steps[index];
        step.state = StepState::Blocked;
        step.data = data;
        record.advance(Event::Blocked);
        record.next_step_index = Some(index);
        let now = elapsed_ms(self.0.started);
        let cancelled = entry.cancelled.load(Ordering::Acquire);
        if let Some(outcome) = &state.outcome {
            Self::finish(&mut record, index, outcome, now, cancelled);
        } else {
            record.pending = Some((self.clone(), index));
            if cancelled && entry.cancel_locked(&mut record, now).is_some() {
                return;
            }
            state.waiting.retain(|other| {
                other.upgrade().is_some_and(|other| {
                    other
                        .record
                        .lock()
                        .unwrap()
                        .pending
                        .as_ref()
                        .is_some_and(|(watch, _)| Arc::ptr_eq(&watch.0, &self.0))
                })
            });
            state.waiting.push(Arc::downgrade(entry));
            let _ = self.0.authority.compare_exchange(
                AWAITING_ATTACHMENT,
                UNCLAIMED,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    fn resolve(&self, outcome: Result<Value, Value>) {
        let mut state = self.0.state.lock().unwrap();
        if state.outcome.is_some() {
            return;
        }
        let now = elapsed_ms(self.0.started);
        for entry in state.waiting.drain(..).filter_map(|entry| entry.upgrade()) {
            let mut record = entry.record.lock().unwrap();
            if let Some((watch, index)) = &record.pending
                && Arc::ptr_eq(&self.0, &watch.0)
            {
                let index = *index;
                Self::finish(
                    &mut record,
                    index,
                    &outcome,
                    now,
                    entry.cancelled.load(Ordering::Acquire),
                );
            }
        }
        state.outcome = Some(outcome);
    }
}

struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct NativeTasks {
    registry: Mutex<Registry>,
    confirmations: Mutex<BTreeMap<String, Weak<Confirmation>>>,
    active: Arc<AtomicUsize>,
    started: Instant,
    ttl: Duration,
}

impl Default for NativeTasks {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeTasks {
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_TTL_MS).unwrap()
    }

    pub fn with_ttl(milliseconds: i64) -> Option<Self> {
        (milliseconds > 0).then(|| Self {
            registry: Mutex::new(Registry::default()),
            confirmations: Mutex::new(BTreeMap::new()),
            active: Arc::new(AtomicUsize::new(0)),
            started: Instant::now(),
            ttl: Duration::from_millis(milliseconds as u64),
        })
    }

    fn now(&self) -> i64 {
        elapsed_ms(self.started)
    }

    fn purge(&self, registry: &mut Registry) {
        registry.entries.retain(|_, entry| {
            entry
                .record
                .lock()
                .unwrap()
                .finished_at
                .is_none_or(|at| at.elapsed() < self.ttl)
        });
    }

    pub fn submit(
        &self,
        id: String,
        plan: Plan,
        run: impl FnMut(usize, u64, &AtomicBool) -> StepOutcome + Send + 'static,
    ) -> Result<TaskSnapshot, SubmitError> {
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(SubmitError::InvalidId);
        }
        if !(1..=MAX_STEPS).contains(&plan.steps.len())
            || plan.revisions.is_empty()
            || plan.revisions.len() > plan.steps.len()
            || plan
                .revisions
                .iter()
                .copied()
                .chain(plan.steps.iter().filter_map(|step| step.expected_revision))
                .any(|revision| !(1..=MAX_REVISION).contains(&revision))
        {
            return Err(SubmitError::InvalidPlan);
        }
        let steps = plan
            .steps
            .iter()
            .enumerate()
            .map(|(step_index, step)| StepResult {
                step_index,
                session: step.session,
                state: StepState::NotExecuted,
                data: Value::Null,
            })
            .collect();
        let state = State::new(self.now(), plan).ok_or(SubmitError::InvalidPlan)?;
        let record = Record {
            state,
            steps,
            pending: None,
            next_step_index: None,
            finished_at: None,
        };
        let queued = record.snapshot(None);
        let entry = Arc::new(Entry {
            cancelled: AtomicBool::new(false),
            record: Mutex::new(record),
        });
        let mut registry = self.registry.lock().unwrap();
        if registry.stopped {
            return Err(SubmitError::Stopped);
        }
        self.purge(&mut registry);
        if registry.entries.contains_key(&id) {
            return Err(SubmitError::DuplicateId);
        }
        // The registry lock serializes increases. Workers can only decrease the count.
        if self.active.load(Ordering::Acquire) >= MAX_WORKERS {
            return Err(SubmitError::Full);
        }
        self.active.fetch_add(1, Ordering::AcqRel);
        let permit = Permit(Arc::clone(&self.active));
        if registry.entries.len() == MAX_RETAINED {
            let oldest = registry
                .entries
                .iter()
                .filter_map(|(id, entry)| {
                    let record = entry.record.lock().unwrap();
                    (!record.state.retained()).then_some((record.finished_at?, id))
                })
                .min()
                .map(|(_, id)| id.clone())
                .ok_or(SubmitError::Full)?;
            registry.entries.remove(&oldest);
        }
        registry.entries.insert(id.clone(), Arc::clone(&entry));
        drop(registry);
        if thread::Builder::new()
            .name("adl-native-batch".into())
            .spawn(move || drive(entry, run, permit))
            .is_err()
        {
            self.registry.lock().unwrap().entries.remove(&id);
            return Err(SubmitError::Full);
        }
        Ok(queued)
    }

    pub fn inspect(&self, id: &str, cancel: bool) -> Option<TaskSnapshot> {
        let mut registry = self.registry.lock().unwrap();
        self.purge(&mut registry);
        let entry = registry.entries.get(id)?;
        let mut record = entry.record.lock().unwrap();
        let cancelled = cancel
            .then(|| entry.cancel_locked(&mut record, self.now()))
            .flatten();
        Some(record.snapshot(cancelled))
    }

    pub fn cancel_all(&self) -> Vec<String> {
        let mut registry = self.registry.lock().unwrap();
        registry.stopped = true;
        registry
            .entries
            .iter()
            .filter_map(|(id, entry)| entry.cancel(self.now()).map(|_| id.clone()))
            .collect()
    }

    pub fn stopped(&self) -> bool {
        self.registry.lock().unwrap().stopped
    }

    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        while self.active.load(Ordering::Acquire) != 0 {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        true
    }

    /// Acquire while the adapter lock still proves this exact ticket is pending.
    pub fn watch_confirmation(&self, confirmation_id: &str) -> ConfirmationWatch {
        let mut confirmations = self.confirmations.lock().unwrap();
        if let Some(watch) = confirmations.get(confirmation_id).and_then(Weak::upgrade) {
            return ConfirmationWatch(watch);
        }
        confirmations.retain(|_, watch| watch.strong_count() != 0);
        let watch = Arc::new(Confirmation {
            id: confirmation_id.to_owned(),
            started: self.started,
            authority: AtomicU8::new(UNCLAIMED),
            state: Mutex::new(ConfirmationState::default()),
        });
        confirmations.insert(confirmation_id.to_owned(), Arc::downgrade(&watch));
        ConfirmationWatch(watch)
    }

    /// Resolve a blocked step from its actual one-shot action outcome.
    pub fn resolve_confirmation(&self, confirmation_id: &str, outcome: Result<Value, Value>) {
        let watch = self
            .confirmations
            .lock()
            .unwrap()
            .get(confirmation_id)
            .and_then(Weak::upgrade);
        if let Some(watch) = watch {
            ConfirmationWatch(watch).resolve(outcome);
        }
    }
}

fn drive(
    entry: Arc<Entry>,
    mut run: impl FnMut(usize, u64, &AtomicBool) -> StepOutcome,
    _permit: Permit,
) {
    let mut record = entry.record.lock().unwrap();
    if entry.cancelled.load(Ordering::Acquire) {
        record.finish(Event::Failed { aborted: true });
        return;
    }
    record.advance(Event::Start);
    loop {
        let aborted = entry.cancelled.load(Ordering::Acquire);
        let instruction = task::next(&record.state, aborted).expect("running task instruction");
        let (index, revision) = match instruction {
            Instruction::Finish => {
                record.finish(Event::Completed);
                return;
            }
            Instruction::Cancel => {
                record.finish(Event::Failed { aborted: true });
                return;
            }
            Instruction::Run {
                step_index,
                expected_revision,
            } => (step_index, expected_revision),
        };
        drop(record);
        let outcome = catch_unwind(AssertUnwindSafe(|| run(index, revision, &entry.cancelled)))
            .unwrap_or(StepOutcome::Failure { data: Value::Null });
        let outcome = match outcome {
            StepOutcome::Blocked {
                confirmation_id,
                data,
                watch,
            } if watch.0.id == confirmation_id => {
                watch.block(&entry, index, data);
                return;
            }
            StepOutcome::Blocked { .. } => StepOutcome::Failure { data: Value::Null },
            outcome => outcome,
        };
        record = entry.record.lock().unwrap();
        let step = &mut record.steps[index];
        match outcome {
            StepOutcome::Ok { revision, data } => {
                step.state = StepState::Ok;
                step.data = data;
                record.advance(Event::StepCompleted { revision });
            }
            StepOutcome::Failure { data } => {
                step.state = StepState::Failed;
                step.data = data;
                record.advance(Event::StepFailed);
                let aborted = entry.cancelled.load(Ordering::Acquire);
                record.finish(Event::Failed { aborted });
                return;
            }
            StepOutcome::Blocked { .. } => unreachable!(),
        }
    }
}
