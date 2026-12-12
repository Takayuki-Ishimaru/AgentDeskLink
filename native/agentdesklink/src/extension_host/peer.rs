//! The sidecar's end of the connection: requests to the shim with their
//! pending table, responses and notifications to the shim, and the production
//! implementation of `trait VsCode`.
//!
//! `Peer` owns no sidecar state and its methods take none, so a caller cannot
//! pass a state reference into a call to the shim. Every method that waits
//! starts with `ensure_may_block`, which refuses to run inside `Shared::with`
//! or on the reader thread. Sending never blocks: all output goes through the
//! bounded `SendQueue` and one writer thread.

use super::{
    host::{
        Cancel, ConfigTarget, HostAction, Level, OpenDialog, StateScope, UiMessage, VsCode,
        ensure_may_block,
    },
    log::{Direction, Trace},
    wire::{
        self, CANCEL_METHOD, MAX_LOG_BYTES, Outgoing, PushError, RpcError, SendQueue, WireError,
    },
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Write,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Deadline for `config.update` and `state.update`.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for `host.run`, except `installVsix`.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10);
/// Deadline for `host.run installVsix`.
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(120);

struct Slot {
    method: String,
    outcome: Mutex<Option<Result<Value, RpcError>>>,
    done: Condvar,
}

impl Slot {
    /// First writer wins; returns whether this call decided the outcome.
    fn resolve(&self, result: Result<Value, RpcError>) -> bool {
        let mut outcome = self.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        if outcome.is_some() {
            return false;
        }
        *outcome = Some(result);
        drop(outcome);
        self.done.notify_all();
        true
    }
}

struct Pending {
    next_id: u64,
    slots: HashMap<u64, Arc<Slot>>,
    closed: bool,
}

struct Inner {
    queue: Arc<SendQueue>,
    pending: Mutex<Pending>,
    trace: Arc<Trace>,
    /// Called once when the connection cannot continue (send-queue overflow).
    fatal: Box<dyn Fn(&'static str) + Send + Sync>,
}

#[derive(Clone)]
pub struct Peer {
    inner: Arc<Inner>,
}

impl Peer {
    pub fn new(
        queue: Arc<SendQueue>,
        trace: Arc<Trace>,
        fatal: impl Fn(&'static str) + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                queue,
                pending: Mutex::new(Pending {
                    next_id: 1,
                    slots: HashMap::new(),
                    closed: false,
                }),
                trace,
                fatal: Box::new(fatal),
            }),
        }
    }

    fn pending(&self) -> MutexGuard<'_, Pending> {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, message: Outgoing) -> bool {
        match self.inner.queue.push(message) {
            Ok(()) => true,
            Err(PushError::Closed) => false,
            Err(PushError::Overflow) => {
                self.fail("extension host send queue overflowed");
                false
            }
        }
    }

    /// Ends the connection because of an error on the sidecar's side.
    pub fn fail(&self, reason: &'static str) {
        if self.close() {
            (self.inner.fatal)(reason);
        }
    }

    /// Fails every pending and future request with `closed`. Returns true for
    /// the call that closed the peer. Queued output is still written.
    pub fn close(&self) -> bool {
        let slots = {
            let mut pending = self.pending();
            if pending.closed {
                return false;
            }
            pending.closed = true;
            std::mem::take(&mut pending.slots)
        };
        for slot in slots.into_values() {
            slot.resolve(Err(RpcError::closed()));
        }
        true
    }

    /// Sends a request to the shim and waits for the answer, the deadline or
    /// `cancel`, whichever comes first. A deadline or cancellation sends
    /// `$/cancel` and returns at once; an answer that arrives later is ignored.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Option<Duration>,
        cancel: &Cancel,
    ) -> Result<Value, RpcError> {
        ensure_may_block(method)?;
        let slot = Arc::new(Slot {
            method: method.to_owned(),
            outcome: Mutex::new(None),
            done: Condvar::new(),
        });
        let id = {
            // The id is assigned and the line queued under one lock, so ids
            // reach the shim in increasing order.
            let mut pending = self.pending();
            if pending.closed {
                return Err(RpcError::closed());
            }
            let id = pending.next_id;
            let line = wire::encode_request(id, method, &params);
            if !wire::fits(&line) {
                return Err(RpcError::too_large());
            }
            pending.next_id += 1;
            pending.slots.insert(id, Arc::clone(&slot));
            match self.inner.queue.push(Outgoing::Line(line)) {
                Ok(()) => {}
                Err(error) => {
                    pending.slots.remove(&id);
                    drop(pending);
                    if error == PushError::Overflow {
                        self.fail("extension host send queue overflowed");
                    }
                    return Err(RpcError::closed());
                }
            }
            id
        };
        self.inner
            .trace
            .request(Direction::Sent, id, method, &params);
        let subscription = {
            let peer = self.clone();
            let slot = Arc::clone(&slot);
            cancel.subscribe(move || peer.abandon(id, &slot, RpcError::cancelled()))
        };
        let until = deadline.map(|deadline| Instant::now() + deadline);
        let mut outcome = slot.outcome.lock().unwrap_or_else(PoisonError::into_inner);
        let result = loop {
            if let Some(result) = outcome.take() {
                // Keep the slot decided so that late resolvers lose.
                *outcome = Some(Err(RpcError::closed()));
                break result;
            }
            outcome = match until {
                None => slot
                    .done
                    .wait(outcome)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(until) => match until.checked_duration_since(Instant::now()) {
                    Some(left) => {
                        slot.done
                            .wait_timeout(outcome, left)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                    None => {
                        drop(outcome);
                        self.abandon(id, &slot, RpcError::timeout());
                        slot.outcome.lock().unwrap_or_else(PoisonError::into_inner)
                    }
                },
            };
        };
        drop(outcome);
        drop(subscription);
        result
    }

    /// Gives up on request `id` with `error` unless it is already decided.
    fn abandon(&self, id: u64, slot: &Slot, error: RpcError) {
        if slot.resolve(Err(error)) {
            self.pending().slots.remove(&id);
            self.notify(CANCEL_METHOD, &json!({"id": id}));
        }
    }

    /// Delivers a response from the shim. A response to a request that was
    /// already decided (cancelled, timed out) is ignored; one to an id that
    /// was never issued is a protocol violation.
    pub fn resolve(&self, id: u64, result: Result<Value, RpcError>) -> Result<(), WireError> {
        let slot = {
            let mut pending = self.pending();
            if id >= pending.next_id {
                return Err(WireError::Malformed("response to a request never sent"));
            }
            pending.slots.remove(&id)
        };
        self.inner.trace.response(
            Direction::Received,
            id,
            slot.as_deref().map(|slot| slot.method.as_str()),
            &result,
        );
        if let Some(slot) = slot {
            slot.resolve(result);
        }
        Ok(())
    }

    /// Answers request `id` from the shim. The router guarantees one call per
    /// request.
    pub fn respond(&self, id: u64, method: &str, result: &Result<Value, RpcError>) {
        self.inner
            .trace
            .response(Direction::Sent, id, Some(method), result);
        self.push(Outgoing::Line(wire::encode_response(id, result)));
    }

    /// Sends a notification that is neither coalesced nor dropped.
    pub fn notify(&self, method: &str, params: &Value) {
        let line = wire::encode_notification(method, params);
        if !wire::fits(&line) {
            eprintln!("agentdesklink: dropped an oversized {method} notification");
            return;
        }
        self.inner
            .trace
            .notification(Direction::Sent, method, params);
        self.push(Outgoing::Line(line));
    }

    fn done(&self, method: &str, params: Value, deadline: Duration) -> Result<(), RpcError> {
        self.request(method, params, Some(deadline), &Cancel::new())
            .map(|_| ())
    }
}

fn choice(reply: Value) -> Result<Option<String>, RpcError> {
    match reply {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        _ => Err(RpcError::internal()),
    }
}

impl VsCode for Peer {
    fn config_update(
        &self,
        key: &str,
        value: &Value,
        target: ConfigTarget,
    ) -> Result<(), RpcError> {
        self.done(
            "config.update",
            json!({"key": key, "value": value, "target": target.wire()}),
            WRITE_TIMEOUT,
        )
    }

    fn state_update(&self, scope: StateScope, key: &str, value: &Value) -> Result<(), RpcError> {
        self.done(
            "state.update",
            json!({"scope": scope.wire(), "key": key, "value": value}),
            WRITE_TIMEOUT,
        )
    }

    fn ui_message(&self, message: &UiMessage, cancel: &Cancel) -> Result<Option<String>, RpcError> {
        let items: Vec<_> = message
            .items
            .iter()
            .map(|item| json!({"id": item.id, "title": item.title, "close": item.close}))
            .collect();
        let params = json!({
            "level": message.level.wire(),
            "text": message.text,
            "modal": message.modal,
            "detail": message.detail,
            "items": items,
        });
        let picked = choice(self.request("ui.message", params, None, cancel)?)?;
        // An id that was not offered is never treated as a decision.
        match picked {
            Some(id) if !message.items.iter().any(|item| item.id == id) => {
                Err(RpcError::internal())
            }
            other => Ok(other),
        }
    }

    fn ui_open_dialog(
        &self,
        dialog: &OpenDialog,
        cancel: &Cancel,
    ) -> Result<Option<String>, RpcError> {
        let params = json!({
            "title": dialog.title,
            "openLabel": dialog.open_label,
            "defaultPath": dialog.default_path,
            "canSelectFiles": dialog.files,
            "canSelectFolders": dialog.folders,
            "filters": dialog.filters,
        });
        choice(self.request("ui.openDialog", params, None, cancel)?)
    }

    fn host_run(&self, action: &HostAction) -> Result<(), RpcError> {
        let (params, deadline) = match action {
            HostAction::OpenSettings => (json!({"action": "openSettings"}), RUN_TIMEOUT),
            HostAction::FocusPanel => (json!({"action": "focusPanel"}), RUN_TIMEOUT),
            HostAction::InstallVsix { path } => (
                json!({"action": "installVsix", "path": path}),
                INSTALL_TIMEOUT,
            ),
            HostAction::ReloadWindow => (json!({"action": "reloadWindow"}), RUN_TIMEOUT),
            HostAction::ShowLog => (json!({"action": "showLog"}), RUN_TIMEOUT),
        };
        self.done("host.run", params, deadline)
    }

    fn log(&self, level: Level, text: &str) {
        let text = wire::truncate(text, MAX_LOG_BYTES);
        self.inner.trace.notification(
            Direction::Sent,
            "log",
            &json!({"level": level.wire(), "bytes": text.len()}),
        );
        self.push(Outgoing::Log {
            level: level.wire(),
            text: text.to_owned(),
        });
    }

    fn mcp_changed(&self) {
        self.inner
            .trace
            .notification(Direction::Sent, "mcp.changed", &json!({}));
        self.push(Outgoing::McpChanged);
    }

    fn panel_post(&self, message: &Value) {
        let params = json!({"message": message});
        let line = wire::encode_notification("panel.post", &params);
        if !wire::fits(&line) {
            eprintln!("agentdesklink: dropped an oversized panel.post notification");
            return;
        }
        self.inner
            .trace
            .notification(Direction::Sent, "panel.post", &params);
        self.push(Outgoing::PanelPost(line));
    }
}

/// Starts the only thread that writes to the shim. It ends when the queue is
/// closed and drained, or when writing fails (`on_error` is then called once).
pub fn spawn_writer(
    queue: Arc<SendQueue>,
    mut output: impl Write + Send + 'static,
    on_error: impl FnOnce() + Send + 'static,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("adl-extension-host-writer".into())
        .spawn(move || {
            while let Some(line) = queue.pop() {
                if output
                    .write_all(&line)
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    queue.close();
                    on_error();
                    return;
                }
            }
        })
        .expect("cannot start the extension host writer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_host::{
        host::{Shared, UiItem, mark_reader_thread},
        wire::{Incoming, code},
    };
    use std::{
        io,
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc::{Receiver, Sender, channel},
        },
    };

    const WAIT: Duration = Duration::from_secs(10);

    /// Collects lines; while the gate is shut, a write blocks like a full pipe.
    struct Sink {
        lines: Sender<Vec<u8>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let (open, changed) = &*self.gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = changed.wait(open).unwrap();
            }
            self.lines
                .send(bytes.to_vec())
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Fixture {
        peer: Peer,
        queue: Arc<SendQueue>,
        lines: Receiver<Vec<u8>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        fatal: Arc<Mutex<Vec<&'static str>>>,
    }

    impl Fixture {
        fn new(open: bool) -> Self {
            let queue = Arc::new(SendQueue::new(wire::SEND_QUEUE_CAPACITY));
            let (sender, lines) = channel();
            let gate = Arc::new((Mutex::new(open), Condvar::new()));
            let fatal = Arc::new(Mutex::new(Vec::new()));
            let record = Arc::clone(&fatal);
            let peer = Peer::new(
                Arc::clone(&queue),
                Arc::new(Trace::disabled()),
                move |reason| record.lock().unwrap().push(reason),
            );
            spawn_writer(
                Arc::clone(&queue),
                Sink {
                    lines: sender,
                    gate: Arc::clone(&gate),
                },
                || {},
            );
            Self {
                peer,
                queue,
                lines,
                gate,
                fatal,
            }
        }

        fn open(&self) {
            *self.gate.0.lock().unwrap() = true;
            self.gate.1.notify_all();
        }

        fn next(&self) -> Incoming {
            let line = self
                .lines
                .recv_timeout(WAIT)
                .expect("a line from the sidecar");
            wire::parse(&line[..line.len() - 1]).unwrap()
        }

        fn next_request(&self) -> (u64, String, Value) {
            match self.next() {
                Incoming::Request { id, method, params } => (id, method, params),
                other => panic!("expected a request, got {other:?}"),
            }
        }

        fn call(
            &self,
            cancel: &Cancel,
            deadline: Option<Duration>,
        ) -> JoinHandle<Result<Value, RpcError>> {
            let peer = self.peer.clone();
            let cancel = cancel.clone();
            thread::spawn(move || {
                peer.request("host.run", json!({"action": "showLog"}), deadline, &cancel)
            })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.open();
            self.queue.close();
        }
    }

    #[test]
    fn requests_use_increasing_ids_and_receive_their_own_answers() {
        let fixture = Fixture::new(true);
        let first = fixture.call(&Cancel::new(), None);
        let (first_id, method, params) = fixture.next_request();
        let second = fixture.call(&Cancel::new(), None);
        let (second_id, ..) = fixture.next_request();
        assert_eq!((first_id, second_id), (1, 2));
        assert_eq!(
            (method.as_str(), &params),
            ("host.run", &json!({"action": "showLog"}))
        );
        fixture.peer.resolve(2, Ok(json!("two"))).unwrap();
        fixture
            .peer
            .resolve(1, Err(RpcError::new("rejected", "no")))
            .unwrap();
        assert_eq!(second.join().unwrap(), Ok(json!("two")));
        assert_eq!(first.join().unwrap().unwrap_err().code, "rejected");
    }

    #[test]
    fn a_response_to_an_id_never_issued_is_a_protocol_violation() {
        let fixture = Fixture::new(true);
        assert!(fixture.peer.resolve(1, Ok(Value::Null)).is_err());
        let call = fixture.call(&Cancel::new(), None);
        fixture.next_request();
        assert!(fixture.peer.resolve(2, Ok(Value::Null)).is_err());
        fixture.peer.resolve(1, Ok(Value::Null)).unwrap();
        call.join().unwrap().unwrap();
        // A duplicate answer cannot be told from a late one and is ignored.
        fixture.peer.resolve(1, Ok(Value::Null)).unwrap();
    }

    #[test]
    fn cancelling_returns_at_once_sends_cancel_and_ignores_the_late_answer() {
        let fixture = Fixture::new(true);
        let cancel = Cancel::new();
        let call = fixture.call(&cancel, None);
        let (id, ..) = fixture.next_request();
        cancel.cancel();
        assert!(call.join().unwrap().unwrap_err().is(code::CANCELLED));
        assert_eq!(
            fixture.next(),
            Incoming::Notification {
                method: CANCEL_METHOD.into(),
                params: json!({"id": id})
            }
        );
        fixture.peer.resolve(id, Ok(json!("late"))).unwrap();
        // A token cancelled beforehand cancels the request it is given.
        let call = fixture.call(&cancel, None);
        assert!(call.join().unwrap().unwrap_err().is(code::CANCELLED));
    }

    #[test]
    fn a_cancel_that_crosses_the_response_yields_exactly_one_outcome() {
        let fixture = Fixture::new(true);
        let mut answered = 0;
        let mut cancelled = 0;
        for round in 0..300 {
            let cancel = Cancel::new();
            let call = fixture.call(&cancel, None);
            let (id, ..) = fixture.next_request();
            let responder = {
                let peer = fixture.peer.clone();
                thread::spawn(move || peer.resolve(id, Ok(json!(round))))
            };
            let canceller = {
                let cancel = cancel.clone();
                thread::spawn(move || cancel.cancel())
            };
            responder.join().unwrap().unwrap();
            canceller.join().unwrap();
            match call.join().unwrap() {
                Ok(value) => {
                    assert_eq!(value, json!(round));
                    answered += 1;
                }
                Err(error) => {
                    assert!(error.is(code::CANCELLED));
                    cancelled += 1;
                    // `$/cancel` is sent exactly when the caller saw `cancelled`.
                    assert_eq!(
                        fixture.next(),
                        Incoming::Notification {
                            method: CANCEL_METHOD.into(),
                            params: json!({"id": id})
                        }
                    );
                }
            }
        }
        assert_eq!(answered + cancelled, 300);
        assert!(
            fixture.lines.try_recv().is_err(),
            "no stray cancel was sent"
        );
        assert!(fixture.peer.pending().slots.is_empty());
    }

    #[test]
    fn a_deadline_ends_the_wait_and_cancels_the_request() {
        let fixture = Fixture::new(true);
        let call = fixture.call(&Cancel::new(), Some(Duration::from_millis(50)));
        let (id, ..) = fixture.next_request();
        assert!(call.join().unwrap().unwrap_err().is(code::TIMEOUT));
        assert_eq!(
            fixture.next(),
            Incoming::Notification {
                method: CANCEL_METHOD.into(),
                params: json!({"id": id})
            }
        );
        fixture.peer.resolve(id, Ok(Value::Null)).unwrap();
    }

    #[test]
    fn closing_fails_requests_in_flight_and_later_ones() {
        let fixture = Fixture::new(true);
        let calls: Vec<_> = (0..8).map(|_| fixture.call(&Cancel::new(), None)).collect();
        for _ in 0..8 {
            fixture.next_request();
        }
        assert!(fixture.peer.close());
        assert!(!fixture.peer.close());
        for call in calls {
            assert!(call.join().unwrap().unwrap_err().is(code::CLOSED));
        }
        let late = fixture.call(&Cancel::new(), None);
        assert!(late.join().unwrap().unwrap_err().is(code::CLOSED));
        assert!(
            fixture.fatal.lock().unwrap().is_empty(),
            "end of input is not a failure"
        );
    }

    #[test]
    fn a_close_that_crosses_a_response_never_hangs_the_caller() {
        let fixture = Fixture::new(true);
        for _ in 0..200 {
            let call = fixture.call(&Cancel::new(), None);
            let (id, ..) = fixture.next_request();
            let peer = fixture.peer.clone();
            let slots = thread::spawn(move || {
                let slots = std::mem::take(&mut peer.pending().slots);
                for slot in slots.into_values() {
                    slot.resolve(Err(RpcError::closed()));
                }
            });
            let _ = fixture.peer.resolve(id, Ok(json!(1)));
            slots.join().unwrap();
            match call.join().unwrap() {
                Ok(value) => assert_eq!(value, json!(1)),
                Err(error) => assert!(error.is(code::CLOSED)),
            }
        }
    }

    #[test]
    fn overflow_while_a_request_is_pending_fails_the_request_and_the_connection() {
        let fixture = Fixture::new(false);
        let call = fixture.call(&Cancel::new(), None);
        // The writer holds the request at the shut gate; fill the queue behind it.
        let started = Instant::now();
        loop {
            let pending = fixture.peer.pending();
            if !pending.slots.is_empty() && fixture.queue.stats().queued == 0 {
                break;
            }
            drop(pending);
            assert!(started.elapsed() < WAIT);
            thread::yield_now();
        }
        for index in 1..wire::SEND_QUEUE_CAPACITY {
            fixture.peer.notify("probe", &json!({"index": index}));
        }
        fixture.peer.mcp_changed();
        assert_eq!(fixture.queue.stats().queued, wire::SEND_QUEUE_CAPACITY);
        // A log line is dropped and a duplicate is coalesced: neither overflows.
        fixture.peer.log(Level::Info, "dropped");
        fixture.peer.mcp_changed();
        assert!(fixture.fatal.lock().unwrap().is_empty());
        fixture.peer.notify("probe", &json!({"index": "last"}));
        assert_eq!(
            *fixture.fatal.lock().unwrap(),
            ["extension host send queue overflowed"]
        );
        assert!(call.join().unwrap().unwrap_err().is(code::CLOSED));
        fixture.peer.notify("probe", &json!({}));
        assert_eq!(fixture.fatal.lock().unwrap().len(), 1, "reported once");
    }

    #[test]
    fn many_threads_can_call_while_answers_arrive_in_any_order() {
        let fixture = Fixture::new(true);
        let calls: Vec<_> = (0..32)
            .map(|_| fixture.call(&Cancel::new(), None))
            .collect();
        let mut ids: Vec<_> = (0..32).map(|_| fixture.next_request().0).collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "ids are written in increasing order");
        ids.reverse();
        for id in ids {
            fixture.peer.resolve(id, Ok(json!(id))).unwrap();
        }
        let mut seen: Vec<_> = calls
            .into_iter()
            .map(|call| call.join().unwrap().unwrap().as_u64().unwrap())
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, (1..=32).collect::<Vec<_>>());
    }

    #[test]
    fn a_request_under_the_state_lock_or_on_the_reader_thread_is_refused_without_sending() {
        let fixture = Fixture::new(true);
        let state = Shared::new(());
        let peer = fixture.peer.clone();
        let locked = catch_unwind(AssertUnwindSafe(|| {
            state.with(|()| peer.host_run(&HostAction::ShowLog).is_err())
        }));
        assert!(locked.unwrap_or(true));
        let peer = fixture.peer.clone();
        let reader = thread::spawn(move || {
            mark_reader_thread(true);
            catch_unwind(AssertUnwindSafe(|| {
                peer.host_run(&HostAction::ShowLog).is_err()
            }))
            .unwrap_or(true)
        });
        assert!(reader.join().unwrap());
        // Notifications are allowed in both places and nothing else was sent.
        state.with(|()| fixture.peer.mcp_changed());
        assert_eq!(
            fixture.next(),
            Incoming::Notification {
                method: "mcp.changed".into(),
                params: json!({})
            }
        );
        assert!(fixture.peer.pending().slots.is_empty());
    }

    #[test]
    fn effect_requests_have_the_documented_shapes() {
        let fixture = Fixture::new(true);
        let peer = fixture.peer.clone();
        let worker = thread::spawn(move || {
            let cancel = Cancel::new();
            peer.config_update("enabled", &json!(true), ConfigTarget::Workspace)
                .unwrap();
            peer.state_update(
                StateScope::Global,
                "agentdesklink.installedBrowser",
                &Value::Null,
            )
            .unwrap();
            let message = UiMessage {
                level: Level::Warning,
                text: "t".into(),
                modal: true,
                detail: Some("d".into()),
                items: vec![UiItem {
                    id: "approve".into(),
                    title: "Approve".into(),
                    close: false,
                }],
            };
            assert_eq!(
                peer.ui_message(&message, &cancel),
                Ok(Some("approve".into()))
            );
            assert_eq!(peer.ui_message(&message, &cancel), Ok(None));
            assert!(
                peer.ui_message(&message, &cancel)
                    .unwrap_err()
                    .is(code::INTERNAL)
            );
            let dialog = OpenDialog {
                title: "Choose".into(),
                open_label: "Select".into(),
                default_path: None,
                files: true,
                folders: false,
                filters: [("Applications".to_owned(), vec!["exe".to_owned()])].into(),
            };
            assert_eq!(
                peer.ui_open_dialog(&dialog, &cancel),
                Ok(Some("C:\\a.exe".into()))
            );
            peer.host_run(&HostAction::InstallVsix {
                path: "/tmp/a.vsix".into(),
            })
            .unwrap();
        });
        let expected = [
            (
                "config.update",
                json!({"key": "enabled", "value": true, "target": "workspace"}),
                Value::Null,
            ),
            (
                "state.update",
                json!({"scope": "global", "key": "agentdesklink.installedBrowser", "value": null}),
                Value::Null,
            ),
            (
                "ui.message",
                json!({"level": "warning", "text": "t", "modal": true, "detail": "d",
                       "items": [{"id": "approve", "title": "Approve", "close": false}]}),
                json!("approve"),
            ),
            (
                "ui.message",
                json!({"level": "warning", "text": "t", "modal": true, "detail": "d",
                       "items": [{"id": "approve", "title": "Approve", "close": false}]}),
                Value::Null,
            ),
            (
                "ui.message",
                json!({"level": "warning", "text": "t", "modal": true, "detail": "d",
                       "items": [{"id": "approve", "title": "Approve", "close": false}]}),
                json!("not-offered"),
            ),
            (
                "ui.openDialog",
                json!({"title": "Choose", "openLabel": "Select", "defaultPath": null,
                       "canSelectFiles": true, "canSelectFolders": false,
                       "filters": {"Applications": ["exe"]}}),
                json!("C:\\a.exe"),
            ),
            (
                "host.run",
                json!({"action": "installVsix", "path": "/tmp/a.vsix"}),
                Value::Null,
            ),
        ];
        for (method, params, reply) in expected {
            let (id, seen_method, seen_params) = fixture.next_request();
            assert_eq!((seen_method.as_str(), &seen_params), (method, &params));
            fixture.peer.resolve(id, Ok(reply)).unwrap();
        }
        worker.join().unwrap();
    }

    #[test]
    fn log_lines_are_cut_to_eight_kibibytes() {
        let fixture = Fixture::new(true);
        fixture.peer.log(Level::Error, &"あ".repeat(4000));
        let Incoming::Notification { method, params } = fixture.next() else {
            panic!("expected a notification");
        };
        assert_eq!(method, "log");
        assert_eq!(params["level"], "error");
        let text = params["text"].as_str().unwrap();
        assert!(text.len() <= MAX_LOG_BYTES && text.len() > MAX_LOG_BYTES - 3);
    }

    #[test]
    fn an_oversized_request_fails_locally_and_leaves_the_connection_usable() {
        let fixture = Fixture::new(true);
        let big = fixture.peer.request(
            "panel.post",
            json!({"x": "y".repeat(wire::MAX_LINE_BYTES)}),
            None,
            &Cancel::new(),
        );
        assert!(big.unwrap_err().is(code::TOO_LARGE));
        fixture
            .peer
            .panel_post(&json!("y".repeat(wire::MAX_LINE_BYTES)));
        let call = fixture.call(&Cancel::new(), None);
        let (id, ..) = fixture.next_request();
        assert_eq!(id, 1, "the refused request did not consume an id");
        fixture.peer.resolve(id, Ok(Value::Null)).unwrap();
        call.join().unwrap().unwrap();
    }

    #[test]
    fn a_failing_writer_reports_once_and_closes_the_queue() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let queue = Arc::new(SendQueue::new(4));
        let errors = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&errors);
        let writer = spawn_writer(Arc::clone(&queue), Broken, move || {
            count.fetch_add(1, Ordering::SeqCst);
        });
        queue.push(Outgoing::McpChanged).unwrap();
        writer.join().unwrap();
        assert_eq!(errors.load(Ordering::SeqCst), 1);
        assert_eq!(queue.push(Outgoing::McpChanged), Err(PushError::Closed));
    }
}
