//! The broker against real HTTP on its loopback listener, with scripted
//! modals, the settings of `FakeVsCode` and a clock the test can move.
//!
//! `settings`, `policy`, `control` and `provider` (P3) are not involved: the
//! probe gate reads the snapshot, and where one of those modules would call
//! [`revoke`] or [`credentials`], the test makes that call and says so.
//!
//! Every test names the test of `tests/extension/contract.test.cjs` it
//! replaces. The crossing matrix is at the end.

use super::*;
use crate::extension_host::{
    host::{
        ConfigTarget, HostAction, Level, OpenDialog, StateScope, VsCode, ensure_may_block,
        mark_reader_thread,
    },
    testing::FakeVsCode,
};
use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        Mutex,
        atomic::{AtomicI64, AtomicUsize},
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    time::Instant,
};

const EPOCH: &str = "99999999-9999-4999-8999-999999999999";
const EPOCH_2: &str = "88888888-8888-4888-8888-888888888888";
const SITE: &str = "https://example.com";
const OTHER_SITE: &str = "https://other.example";
const SERVER_A: &str = "11111111-1111-4111-8111-111111111111";
const SERVER_B: &str = "22222222-2222-4222-8222-222222222222";
const START: i64 = 1_800_000_000_000;
const WAIT: Duration = Duration::from_secs(20);

// --- scripted modals --------------------------------------------------------

enum Script {
    Answer(Option<&'static str>),
    Fail,
    /// Open until the test answers; a withdrawn modal reports `cancelled`,
    /// as the shim does when `$/cancel` arrives first.
    Polite(Receiver<Option<&'static str>>),
    /// The answer was already on its way when the modal was withdrawn: the
    /// call returns it whatever happened to the cancellation meanwhile.
    Stubborn(Receiver<Option<&'static str>>),
}

/// `FakeVsCode` with its own modal script.
struct Modals {
    fake: Arc<FakeVsCode>,
    script: Mutex<VecDeque<Script>>,
    /// The answer when the script is empty; `None` dismisses.
    fallback: Mutex<Option<&'static str>>,
    shown: Mutex<Vec<UiMessage>>,
    /// Modals whose `Cancel` had fired when the call returned.
    withdrawn: AtomicUsize,
}

impl VsCode for Modals {
    fn config_update(
        &self,
        key: &str,
        value: &Value,
        target: ConfigTarget,
    ) -> Result<(), RpcError> {
        self.fake.config_update(key, value, target)
    }
    fn state_update(&self, scope: StateScope, key: &str, value: &Value) -> Result<(), RpcError> {
        self.fake.state_update(scope, key, value)
    }
    fn ui_message(&self, message: &UiMessage, cancel: &Cancel) -> Result<Option<String>, RpcError> {
        ensure_may_block("ui.message")?;
        let script = self.script.lock().unwrap().pop_front();
        self.shown.lock().unwrap().push(message.clone());
        let answer = match script {
            None => Ok(*self.fallback.lock().unwrap()),
            Some(Script::Answer(answer)) => Ok(answer),
            Some(Script::Fail) => Err(RpcError::failed("the window is gone")),
            Some(Script::Polite(answer)) => loop {
                if cancel.is_cancelled() {
                    break Err(RpcError::cancelled());
                }
                match answer.recv_timeout(Duration::from_millis(2)) {
                    Ok(answer) => break Ok(answer),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break Ok(None),
                }
            },
            Some(Script::Stubborn(answer)) => Ok(answer.recv().unwrap_or(None)),
        };
        if cancel.is_cancelled() {
            self.withdrawn.fetch_add(1, Ordering::SeqCst);
        }
        answer.map(|answer| answer.map(str::to_owned))
    }
    fn ui_open_dialog(
        &self,
        dialog: &OpenDialog,
        cancel: &Cancel,
    ) -> Result<Option<String>, RpcError> {
        self.fake.ui_open_dialog(dialog, cancel)
    }
    fn host_run(&self, action: &HostAction) -> Result<(), RpcError> {
        self.fake.host_run(action)
    }
    fn log(&self, level: Level, text: &str) {
        self.fake.log(level, text);
    }
    fn mcp_changed(&self) {
        self.fake.mcp_changed();
    }
    fn panel_post(&self, message: &Value) {
        self.fake.panel_post(message);
    }
}

// --- HTTP as another local process would speak it ---------------------------

fn http_raw(
    url: &str,
    token: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    extra_headers: &str,
) -> io::Result<(u16, Value)> {
    let authority = url.strip_prefix("http://").expect("a loopback URL");
    let address: SocketAddr = authority.parse().expect("an address");
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    stream.set_read_timeout(Some(WAIT))?;
    let body = body.unwrap_or_default();
    let content = if method == "POST" {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        )
    } else {
        String::new()
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\nAuthorization: Bearer {token}\r\n{content}{extra_headers}\r\n{body}"
    )?;
    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or(io::ErrorKind::InvalidData)?;
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

fn http(creds: &Credentials, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
    http_raw(&creds.url, &creds.token, method, path, body, "").expect("the broker answers")
}

fn item(id: &str) -> String {
    format!("/v1/requests/{id}")
}

fn get(creds: &Credentials, id: &str) -> Value {
    let (status, body) = http(creds, "GET", &item(id), None);
    assert_eq!(status, 200, "{body}");
    body
}

/// `DELETE`: the atomic consume (or cancel).
fn consume(creds: &Credentials, id: &str) -> (String, bool) {
    let (status, body) = http(creds, "DELETE", &item(id), None);
    assert_eq!(status, 200, "{body}");
    (
        body["status"].as_str().unwrap().to_owned(),
        body["consumed_now"].as_bool().unwrap(),
    )
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

/// A held write the MCP server marked eligible for a standing grant.
fn write(origin: &str) -> Value {
    json!({
        "action": "send_request", "surface": "browser", "target": "PUT /api/xhr",
        "origin": origin, "risk": "consequential",
        "grant": {"scope": "site_writes", "origin": origin},
    })
}

/// A consequential click without the grant field.
fn click(origin: &str) -> Value {
    json!({
        "action": "click", "surface": "browser", "target": "Submit order",
        "origin": origin, "risk": "consequential",
    })
}

fn desktop() -> Value {
    json!({
        "action": "click", "surface": "desktop", "target": "Notes window",
        "application": "fixture-app", "role": "button", "name": "Delete all",
        "risk": "consequential",
    })
}

struct Posted {
    code: u16,
    body: Value,
    id: String,
}

impl Posted {
    fn status(&self) -> &str {
        self.body["status"].as_str().unwrap_or_default()
    }
}

// --- fixture ----------------------------------------------------------------

#[derive(Default)]
struct Setup {
    japanese: bool,
    /// Tickets of the real MCP client carry real times.
    real_clock: bool,
    remote: bool,
}

struct Fixture {
    fake: Arc<FakeVsCode>,
    modals: Arc<Modals>,
    context: Arc<Context>,
    gate: Arc<ProbeGate>,
    clock: Arc<AtomicI64>,
    real_clock: bool,
    grant_events: Arc<AtomicUsize>,
    /// The first publication, for `EPOCH`.
    creds: Credentials,
}

impl Fixture {
    /// Ask mode in a trusted workspace with two allowed origins and one
    /// configured desktop application; started, gated and published.
    fn new() -> Self {
        Self::with(Setup::default(), |_| {})
    }

    fn with(setup: Setup, configure: impl FnOnce(&FakeVsCode)) -> Self {
        let fixture = Self::unpublished(setup, configure);
        let creds = credentials(&fixture.context, EPOCH).expect("the approval host is offered");
        Self { creds, ..fixture }
    }

    fn unpublished(setup: Setup, configure: impl FnOnce(&FakeVsCode)) -> Self {
        let fake = FakeVsCode::new();
        fake.declare("enabled", json!(true))
            .declare("operationMode", json!("ask"))
            .declare("browserOrigins", json!([SITE, OTHER_SITE]))
            .declare("allowAllBrowserOrigins", json!(false))
            .declare("allowAllApplications", json!(false))
            .declare("desktopAppId", json!("fixture-app"))
            .declare("desktopAppPath", json!("/Applications/fixture-app.app"));
        configure(&fake);
        let modals = Arc::new(Modals {
            fake: Arc::clone(&fake),
            script: Mutex::default(),
            fallback: Mutex::new(None),
            shown: Mutex::default(),
            withdrawn: AtomicUsize::new(0),
        });
        let mut init = fake.init();
        if setup.japanese {
            init.language = "ja".into();
        }
        if setup.remote {
            init.remote_name = Some("ssh-remote+example".into());
        }
        let context = Context::new(init, modals.clone());
        let clock = Arc::new(AtomicI64::new(START));
        if !setup.real_clock {
            let clock = Arc::clone(&clock);
            context.state.with(|host| {
                host.approval.clock = Some(Arc::new(move || clock.load(Ordering::SeqCst)))
            });
        }
        start(&context);
        let gate = probe_gate(&context);
        let grant_events = Arc::new(AtomicUsize::new(0));
        {
            let grant_events = Arc::clone(&grant_events);
            on_grants_changed(&context, move || {
                grant_events.fetch_add(1, Ordering::SeqCst);
            });
        }
        Self {
            fake,
            modals,
            context,
            gate,
            clock,
            real_clock: setup.real_clock,
            grant_events,
            creds: Credentials {
                url: String::new(),
                token: String::new(),
                epoch: String::new(),
            },
        }
    }

    fn now(&self) -> i64 {
        self.context.state.with(|host| host.approval.now())
    }

    fn advance(&self, millis: i64) {
        assert!(!self.real_clock);
        self.clock.fetch_add(millis, Ordering::SeqCst);
    }

    // What VS Code reports: a `host.changed` with the hooks on the reader thread.
    /// What the router does for `host.changed`, without the other modules:
    /// `policy` would revoke for every setting that matters, which these
    /// tests leave to their explicit `revoke` calls so that the broker's own
    /// narrowing is what they observe.
    fn deliver(&self, cause: Cause, keys: &[&str]) {
        mark_reader_thread(true);
        let snapshot = self.fake.snapshot();
        let seq = snapshot.seq;
        let previous = self
            .context
            .state
            .with(|host| std::mem::replace(&mut host.snapshot, snapshot));
        host_changed(
            &self.context,
            &HostChange {
                seq,
                cause,
                keys: keys.iter().map(|key| (*key).to_owned()).collect(),
                previous,
            },
        );
        mark_reader_thread(false);
    }

    fn set(&self, key: &str, value: Value) {
        self.fake.user_sets(key, value, ConfigTarget::Workspace);
        self.deliver(Cause::Config, &[key]);
    }

    fn set_folders(&self, paths: &[&str]) {
        self.fake.set_folders(paths);
        self.deliver(Cause::Folders, &[]);
    }

    fn set_trusted(&self, trusted: bool) {
        self.fake.set_trusted(trusted);
        self.deliver(Cause::Trust, &[]);
    }

    fn answer(&self, script: Script) {
        self.modals.script.lock().unwrap().push_back(script);
    }

    fn fallback(&self, answer: Option<&'static str>) {
        *self.modals.fallback.lock().unwrap() = answer;
    }

    /// The next modal stays open until the returned sender is used.
    fn hold(&self, stubborn: bool) -> Sender<Option<&'static str>> {
        let (send, receive) = channel();
        self.answer(if stubborn {
            Script::Stubborn(receive)
        } else {
            Script::Polite(receive)
        });
        send
    }

    fn dialogs(&self) -> usize {
        self.modals.shown.lock().unwrap().len()
    }

    fn last_dialog(&self) -> UiMessage {
        self.modals
            .shown
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a dialog was shown")
    }

    fn wait_dialogs(&self, count: usize) {
        let until = Instant::now() + WAIT;
        while self.dialogs() < count {
            assert!(Instant::now() < until, "dialog {count} never opened");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits until every queued modal job has finished.
    fn flush(&self) {
        self.context.lanes.flush(Lane::ApprovalModal);
    }

    fn payload(&self, id: &str, server: &str, epoch: &str, summary: &Value, ttl: i64) -> String {
        json!({
            "v": 1, "request_id": id, "server_id": server, "control_epoch": epoch,
            "binding": "d".repeat(64), "expires_at": self.now() + ttl, "summary": summary,
        })
        .to_string()
    }

    fn post_as(&self, creds: &Credentials, server: &str, summary: &Value) -> Posted {
        let id = new_id();
        let payload = self.payload(&id, server, &creds.epoch, summary, 60_000);
        let (code, body) = http(creds, "POST", "/v1/requests", Some(&payload));
        Posted { code, body, id }
    }

    fn post(&self, summary: &Value) -> Posted {
        self.post_as(&self.creds, SERVER_A, summary)
    }

    /// Polls like the MCP server until the request is decided.
    fn settle(&self, id: &str) -> Value {
        let until = Instant::now() + WAIT;
        loop {
            let reply = get(&self.creds, id);
            if reply["status"] != "pending" {
                return reply;
            }
            assert!(Instant::now() < until, "{id} stayed pending");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Posts, waits for the decision and tells how many dialogs it caused.
    fn decide(&self, server: &str, summary: &Value) -> (Posted, Value, usize) {
        let before = self.dialogs();
        let posted = self.post_as(&self.creds, server, summary);
        if posted.code != 201 {
            return (posted, Value::Null, 0);
        }
        let reply = if posted.status() == "pending" {
            self.settle(&posted.id)
        } else {
            posted.body.clone()
        };
        self.flush();
        (posted, reply, self.dialogs() - before)
    }

    fn dialogs_for(&self, summary: &Value) -> usize {
        let (posted, _, dialogs) = self.decide(SERVER_A, summary);
        assert_eq!(posted.code, 201, "{}", posted.body);
        dialogs
    }

    /// The person presses the site item (or a grant already covers it).
    fn give_grant(&self, server: &str, origin: &str) -> Posted {
        let previous = self.modals.fallback.lock().unwrap().replace("allow-site");
        let (posted, reply, _) = self.decide(server, &write(origin));
        *self.modals.fallback.lock().unwrap() = previous;
        assert_eq!(reply["status"], "approved", "{reply}");
        assert_eq!(reply["granted"], "site_writes", "{reply}");
        posted
    }

    /// The next eligible write is approved without a dialog.
    fn covered(&self) -> bool {
        let (posted, _, dialogs) = self.decide(SERVER_A, &write(SITE));
        dialogs == 0 && posted.status() == "approved" && posted.body["granted"] == "site_writes"
    }

    fn status_of(&self, id: &str) -> Option<&'static str> {
        self.context.state.with(|host| {
            let broker = host.approval.broker.as_ref()?;
            broker.entries.get(id).map(|entry| entry.status.name())
        })
    }

    fn logs(&self, needle: &str) -> Vec<String> {
        self.fake
            .logs()
            .into_iter()
            .filter(|line| line.contains(needle))
            .collect()
    }

    /// A request with these credentials is refused before anything else.
    fn refused(&self, creds: &Credentials) -> bool {
        matches!(
            http_raw(&creds.url, &creds.token, "GET", &item(&new_id()), None, ""),
            Ok((403, _))
        )
    }
}

// --- one-shot approval ------------------------------------------------------

// Replaces "approval broker requires a host modal and consumes a one-shot
// decision atomically".
#[test]
fn a_request_needs_the_modal_and_is_consumed_exactly_once() {
    let fx = Fixture::with(
        Setup {
            japanese: true,
            ..Setup::default()
        },
        |_| {},
    );
    let hold = fx.hold(false);
    let mut summary = click(SITE);
    summary["action"] = json!("fill");
    summary["value"] =
        json!({"kind": "public", "length": 23, "preview": "line one\nsecond\t\"quote\""});
    let posted = fx.post(&summary);
    assert_eq!((posted.code, posted.status()), (201, "pending"));
    assert_eq!(posted.body["v"], 1);
    assert_eq!(posted.body["request_id"], posted.id);
    assert_eq!(posted.body["binding"], "d".repeat(64));
    assert_eq!(posted.body["expires_at"], fx.now() + 60_000);
    assert!(posted.body.get("granted").is_none());
    fx.wait_dialogs(1);
    // Nothing but the modal decides: polling, repeating the POST and trying
    // to consume do not approve.
    assert_eq!(get(&fx.creds, &posted.id)["status"], "pending");
    let shown = fx.last_dialog();
    assert!(shown.modal);
    assert!(shown.text.contains("このブラウザー操作を1回許可しますか"));
    assert!(
        shown.text.contains("\"line one\\nsecond\\t\\\"quote\\\"\""),
        "the multiline preview is visibly escaped: {}",
        shown.text
    );
    assert!(
        shown
            .detail
            .unwrap()
            .contains("ワークスペース: file:///workspace")
    );
    hold.send(Some("approve")).unwrap();
    assert_eq!(fx.settle(&posted.id)["status"], "approved");

    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (creds, id) = (fx.creds.clone(), posted.id.clone());
            thread::spawn(move || consume(&creds, &id))
        })
        .collect();
    let mut results: Vec<_> = racers
        .into_iter()
        .map(|racer| racer.join().unwrap())
        .collect();
    results.sort();
    assert_eq!(
        results,
        [
            ("consumed".to_owned(), false),
            ("consumed".to_owned(), true)
        ],
        "two consumers, one decision"
    );
    assert_eq!(
        consume(&fx.creds, &posted.id),
        ("consumed".to_owned(), false)
    );
    assert_eq!(get(&fx.creds, &posted.id)["status"], "consumed");
}

// The MCP server's own client (`crate::approval`) against the broker: the
// wire contract both ends share.
#[test]
fn the_mcp_servers_client_creates_polls_and_consumes() {
    let fx = Fixture::with(
        Setup {
            real_clock: true,
            ..Setup::default()
        },
        |_| {},
    );
    fx.fallback(Some("approve"));
    let client = crate::approval::Broker::from_settings(
        Some(fx.creds.url.clone()),
        Some(fx.creds.token.clone()),
        Some(fx.creds.epoch.clone()),
    )
    .expect("the published credentials are what the client accepts");
    let mut ticket = crate::approval::Ticket::new("b".repeat(64));
    let created = client.create(&mut ticket, click(SITE)).expect("created");
    assert!(matches!(
        created.status,
        crate::approval::Status::Pending | crate::approval::Status::Approved
    ));
    let until = Instant::now() + WAIT;
    let decision = loop {
        let decision = client.status(&ticket).expect("status");
        if decision.status != crate::approval::Status::Pending {
            break decision;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    };
    assert!(decision.status == crate::approval::Status::Approved);
    assert!(client.consume(&ticket, decision).is_ok());
    assert!(
        client.consume(&ticket, decision).is_err(),
        "a replayed consume gets nothing"
    );

    // A grant the modal created is reported to the client that offered it.
    fx.fallback(Some("allow-site"));
    let mut offered = crate::approval::Ticket::new("c".repeat(64));
    client.create(&mut offered, write(SITE)).expect("created");
    let until = Instant::now() + WAIT;
    let granted = loop {
        let decision = client.status(&offered).expect("status");
        if decision.status != crate::approval::Status::Pending {
            break decision;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    };
    assert!(granted.approved_by_site_grant());
    assert!(client.consume(&offered, granted).is_ok());
    let mut covered = crate::approval::Ticket::new("e".repeat(64));
    let at_post = client.create(&mut covered, write(SITE)).expect("created");
    assert!(at_post.approved_by_site_grant(), "approved inside the POST");
    assert_eq!(fx.dialogs(), 2);
}

// Replaces "the approval dialog says Cancel, Esc and closing deny, and only
// the Approve item approves" (the decision half; the wording is in
// `approval_dialog`).
#[test]
fn only_the_approve_item_approves() {
    let fx = Fixture::new();
    for (script, expected) in [
        (Script::Answer(None), "denied"),
        (Script::Answer(Some("deny")), "denied"),
        (Script::Answer(Some("Approve once")), "denied"),
        (Script::Answer(Some("allow-site")), "denied"),
        (Script::Fail, "denied"),
        (Script::Answer(Some("approve")), "approved"),
    ] {
        fx.answer(script);
        let (posted, reply, dialogs) = fx.decide(SERVER_A, &click(SITE));
        assert_eq!((dialogs, reply["status"].as_str().unwrap()), (1, expected));
        assert!(reply.get("granted").is_none());
        let consumed = consume(&fx.creds, &posted.id);
        assert_eq!(consumed.1, expected == "approved", "{consumed:?}");
    }
    // A failing modal does not stop the queue.
    assert_eq!(fx.dialogs(), 6);
}

// Replaces "a ticket that expires while its approval dialog is open cannot
// be consumed".
#[test]
fn a_ticket_that_expires_while_its_dialog_is_open_cannot_be_consumed() {
    let fx = Fixture::new();
    let hold = fx.hold(true);
    let posted = fx.post(&write(SITE));
    assert_eq!(posted.status(), "pending");
    fx.wait_dialogs(1);
    fx.advance(60_001);
    hold.send(Some("approve")).unwrap();
    fx.flush();
    assert_eq!(fx.status_of(&posted.id), Some("expired"));
    assert_eq!(get(&fx.creds, &posted.id)["status"], "expired");
    assert_eq!(
        consume(&fx.creds, &posted.id),
        ("expired".to_owned(), false)
    );
    // The site item on an expired ticket creates nothing either.
    let hold = fx.hold(true);
    let late = fx.post(&write(SITE));
    fx.wait_dialogs(2);
    fx.advance(60_001);
    hold.send(Some("allow-site")).unwrap();
    fx.flush();
    assert_eq!(fx.status_of(&late.id), Some("expired"));
    assert!(grants(&fx.context).is_empty());
}

#[test]
fn an_approval_does_not_outlive_the_original_expiry_and_the_tombstone_goes_with_it() {
    let fx = Fixture::new();
    fx.fallback(Some("approve"));
    let (posted, reply, _) = fx.decide(SERVER_A, &click(SITE));
    assert_eq!(reply["status"], "approved");
    fx.advance(59_999);
    assert_eq!(get(&fx.creds, &posted.id)["status"], "approved");
    fx.advance(1);
    assert_eq!(
        get(&fx.creds, &posted.id)["status"],
        "expired",
        "approval starts no new window"
    );
    assert_eq!(
        consume(&fx.creds, &posted.id),
        ("expired".to_owned(), false)
    );
    // The next request prunes what has expired.
    fx.dialogs_for(&click(SITE));
    assert_eq!(http(&fx.creds, "GET", &item(&posted.id), None).0, 404);
}

// The ticket's expiry withdraws the modal, and the queue moves on.
#[test]
fn expiry_withdraws_the_open_modal() {
    let fx = Fixture::with(
        Setup {
            real_clock: true,
            ..Setup::default()
        },
        |_| {},
    );
    let _never = fx.hold(false);
    let id = new_id();
    let payload = fx.payload(&id, SERVER_A, EPOCH, &click(SITE), 1_500);
    assert_eq!(
        http(&fx.creds, "POST", "/v1/requests", Some(&payload)).0,
        201
    );
    fx.wait_dialogs(1);
    fx.fallback(Some("approve"));
    let next = fx.post(&click(OTHER_SITE));
    fx.wait_dialogs(2);
    assert_eq!(fx.modals.withdrawn.load(Ordering::SeqCst), 1);
    assert_eq!(fx.status_of(&id), Some("expired"));
    assert_eq!(fx.settle(&next.id)["status"], "approved");
}

// The MCP server cancels a pending request with DELETE: the modal is
// withdrawn and a late answer changes nothing.
#[test]
fn cancelling_a_pending_request_withdraws_its_modal_and_ignores_the_answer() {
    for stubborn in [false, true] {
        let fx = Fixture::new();
        let hold = fx.hold(stubborn);
        let posted = fx.post(&write(SITE));
        fx.wait_dialogs(1);
        assert_eq!(
            consume(&fx.creds, &posted.id),
            ("invalidated".to_owned(), false)
        );
        let _ = hold.send(Some("allow-site"));
        fx.flush();
        assert_eq!(fx.modals.withdrawn.load(Ordering::SeqCst), 1);
        assert_eq!(fx.status_of(&posted.id), Some("invalidated"));
        assert!(grants(&fx.context).is_empty());
        assert_eq!(
            consume(&fx.creds, &posted.id),
            ("invalidated".to_owned(), false)
        );
    }
}

// --- request validation and limits ------------------------------------------

#[test]
fn requests_are_deduplicated_bound_and_bounded() {
    let fx = Fixture::new();
    let _hold = fx.hold(false);
    let id = new_id();
    let payload = fx.payload(&id, SERVER_A, EPOCH, &click(SITE), 60_000);
    let (code, first) = http(&fx.creds, "POST", "/v1/requests", Some(&payload));
    assert_eq!(code, 201);
    // Same id and binding: the existing ticket, not a second one.
    let (code, again) = http(&fx.creds, "POST", "/v1/requests", Some(&payload));
    assert_eq!((code, &again), (200, &first));
    // Same id with another binding or another server: a conflict.
    let mut other: Value = serde_json::from_str(&payload).unwrap();
    other["binding"] = json!("e".repeat(64));
    assert_eq!(
        http(&fx.creds, "POST", "/v1/requests", Some(&other.to_string())),
        (409, json!({"error": "conflict"}))
    );
    other["binding"] = json!("d".repeat(64));
    other["server_id"] = json!(SERVER_B);
    assert_eq!(
        http(&fx.creds, "POST", "/v1/requests", Some(&other.to_string())).0,
        409
    );

    assert_eq!(
        http(&fx.creds, "GET", &item(&new_id()), None),
        (404, json!({"error": "not found"}))
    );
    assert_eq!(http(&fx.creds, "PUT", &item(&new_id()), None).0, 404);
    assert_eq!(
        http(&fx.creds, "PUT", &item(&id), None),
        (405, json!({"error": "method not allowed"}))
    );
    assert_eq!(
        http(&fx.creds, "GET", "/v1/requests/not-a-uuid", None).0,
        404
    );
    assert_eq!(
        http(&fx.creds, "GET", "/v1/approve", None).0,
        404,
        "there is no approval endpoint"
    );
    assert_eq!(get(&fx.creds, &id)["status"], "pending");

    let invalid = |change: &dyn Fn(&mut Value)| {
        let mut body: Value =
            serde_json::from_str(&fx.payload(&new_id(), SERVER_A, EPOCH, &click(SITE), 60_000))
                .unwrap();
        change(&mut body);
        http(&fx.creds, "POST", "/v1/requests", Some(&body.to_string()))
    };
    type Change = Box<dyn Fn(&mut Value)>;
    let cases: Vec<(&str, Change)> = vec![
        ("version", Box::new(|body: &mut Value| body["v"] = json!(2))),
        (
            "request id",
            Box::new(|body: &mut Value| body["request_id"] = json!("1")),
        ),
        (
            "server id",
            Box::new(|body: &mut Value| body["server_id"] = json!("server")),
        ),
        (
            "binding",
            Box::new(|body: &mut Value| body["binding"] = json!("abc")),
        ),
        (
            "already expired",
            Box::new(|body: &mut Value| body["expires_at"] = json!(START)),
        ),
        (
            "too far in the future",
            Box::new(|body: &mut Value| body["expires_at"] = json!(START + 120_001)),
        ),
        (
            "unknown field",
            Box::new(|body: &mut Value| body["approved"] = json!(true)),
        ),
        (
            "unknown summary field",
            Box::new(|body: &mut Value| body["summary"]["approved"] = json!(true)),
        ),
        (
            "unlisted origin",
            Box::new(|body: &mut Value| {
                body["summary"]["origin"] = json!("https://unlisted.example")
            }),
        ),
        (
            "origin with a path",
            Box::new(|body: &mut Value| body["summary"]["origin"] = json!("https://example.com/")),
        ),
        (
            "file origin",
            Box::new(|body: &mut Value| body["summary"]["origin"] = json!("file:///private")),
        ),
        (
            "risk",
            Box::new(|body: &mut Value| body["summary"]["risk"] = json!("none")),
        ),
        (
            "role",
            Box::new(|body: &mut Value| body["summary"]["role"] = json!(7)),
        ),
        (
            "secret with a preview",
            Box::new(|body: &mut Value| {
                body["summary"]["value"] = json!({"kind": "secret", "length": 3, "preview": "abc"});
            }),
        ),
        (
            "too many details",
            Box::new(|body: &mut Value| body["summary"]["details"] = json!(vec!["x"; 26])),
        ),
        (
            "summary over 8 KiB",
            Box::new(|body: &mut Value| {
                body["summary"]["details"] = json!(vec!["x".repeat(400); 25])
            }),
        ),
    ];
    for (name, change) in &cases {
        assert_eq!(
            invalid(change.as_ref()),
            (400, json!({"error": "invalid request"})),
            "{name}"
        );
    }
    assert_eq!(http(&fx.creds, "POST", "/v1/requests", Some("{")).0, 400);
    // An epoch the broker did not publish.
    assert_eq!(
        invalid(&|body| body["control_epoch"] = json!(EPOCH_2)),
        (409, json!({"error": "stale context"}))
    );
    assert_eq!(fx.dialogs(), 1, "no refused request reached the dialog");
}

// Acceptance: 16 pending per window, 8 per server, 16 servers.
#[test]
fn pending_requests_and_servers_are_limited() {
    let fx = Fixture::new();
    let _hold = fx.hold(false);
    let server = |index: usize| format!("{index:08x}-0000-4000-8000-000000000000");
    let limit = (429, json!({"error": "limit"}));
    for _ in 0..MAX_PENDING_PER_SERVER {
        assert_eq!(fx.post_as(&fx.creds, SERVER_A, &click(SITE)).code, 201);
    }
    let ninth = fx.post_as(&fx.creds, SERVER_A, &click(SITE));
    assert_eq!((ninth.code, ninth.body), limit.clone(), "eight per server");
    for _ in 0..MAX_PENDING - MAX_PENDING_PER_SERVER {
        assert_eq!(fx.post_as(&fx.creds, SERVER_B, &click(SITE)).code, 201);
    }
    let seventeenth = fx.post_as(&fx.creds, &server(3), &click(SITE));
    assert_eq!(
        (seventeenth.code, seventeenth.body),
        limit,
        "sixteen per window"
    );
    assert_eq!(fx.dialogs(), 1, "one dialog at a time");

    // Servers: decided requests free the pending slots but a server stays known.
    let fx = Fixture::new();
    fx.fallback(Some("approve"));
    for index in 0..MAX_SERVERS {
        let (posted, reply, _) = fx.decide(&server(index), &click(SITE));
        assert_eq!(
            (posted.code, reply["status"].as_str()),
            (201, Some("approved")),
            "{index}"
        );
    }
    let extra = fx.post_as(&fx.creds, &server(MAX_SERVERS), &click(SITE));
    assert_eq!(
        (extra.code, extra.body),
        (429, json!({"error": "server limit"}))
    );
    assert_eq!(
        fx.post_as(&fx.creds, &server(0), &click(SITE)).code,
        201,
        "a known server"
    );
    // A new credential generation starts a new set of servers.
    revoke(&fx.context, Revocation::Config);
    let next = credentials(&fx.context, EPOCH_2).unwrap();
    assert_eq!(
        fx.post_as(&next, &server(MAX_SERVERS), &click(SITE)).code,
        201
    );
}

// Replaces "desktop approval summaries are validated as strictly as browser
// ones" and the decision half of "a desktop approval summary for the
// configured application is shown as a native action with app data and can
// be approved once".
#[test]
fn desktop_summaries_are_validated_and_approved_for_the_configured_application_only() {
    let fx = Fixture::new();
    fx.fallback(Some("approve"));
    let change = |edit: &dyn Fn(&mut Value)| {
        let mut summary = desktop();
        edit(&mut summary);
        summary
    };
    let rejected = [
        change(&|summary| summary["application"] = json!("other-app")),
        change(&|summary| summary["origin"] = json!(SITE)),
        change(&|summary| summary["risk"] = json!("credential")),
        change(&|summary| {
            summary.as_object_mut().unwrap().remove("role");
        }),
        change(&|summary| {
            summary.as_object_mut().unwrap().remove("name");
        }),
        change(&|summary| {
            summary.as_object_mut().unwrap().remove("application");
        }),
        change(&|summary| summary["application"] = json!("fixture-app\u{0}")),
        change(&|summary| summary["application"] = json!("x".repeat(129))),
        change(&|summary| summary["surface"] = json!("native")),
        change(&|summary| summary["grant"] = json!({"scope": "site_writes", "origin": SITE})),
        {
            let mut browser = click(SITE);
            browser["application"] = json!("fixture-app");
            browser
        },
    ];
    for summary in &rejected {
        assert_eq!(fx.post(summary).code, 400, "{summary}");
    }
    assert_eq!(fx.dialogs(), 0, "no dialog for a rejected summary");
    let (posted, reply, dialogs) = fx.decide(SERVER_A, &desktop());
    assert_eq!(
        (posted.code, reply["status"].as_str(), dialogs),
        (201, Some("approved"), 1)
    );
    let shown = fx.last_dialog();
    assert!(shown.text.starts_with("Approve this desktop action once?"));
    assert_eq!(shown.items.len(), 2);
    assert_eq!(
        consume(&fx.creds, &posted.id),
        ("consumed".to_owned(), true)
    );
    fx.answer(Script::Answer(None));
    assert_eq!(
        fx.decide(SERVER_A, &desktop()).1["status"],
        "denied",
        "Esc denies a native action too"
    );

    // Without a configured application there are no desktop approvals.
    let none = Fixture::with(Setup::default(), |fake| {
        fake.declare("desktopAppId", json!(""));
    });
    assert_eq!(none.post(&desktop()).code, 400);
    // A queued desktop request ends when another application is configured.
    let fx = Fixture::new();
    let hold = fx.hold(false);
    let first = fx.post(&click(SITE));
    let queued = fx.post(&desktop());
    fx.wait_dialogs(1);
    fx.set("desktopAppId", json!("another-app"));
    assert_eq!(fx.status_of(&queued.id), Some("invalidated"));
    hold.send(None).unwrap();
    fx.flush();
    assert_eq!(fx.status_of(&first.id), Some("denied"));
    assert_eq!(fx.status_of(&queued.id), Some("invalidated"));
    assert_eq!(fx.dialogs(), 1);
}

// Replaces "the broker validates the grant field strictly".
#[test]
fn the_grant_field_is_validated_strictly() {
    let fx = Fixture::new();
    fx.fallback(Some("approve"));
    let with = |grant: Value| {
        let mut summary = write(SITE);
        summary["grant"] = grant;
        summary
    };
    let bad = [
        with(json!("site_writes")),
        with(json!([])),
        with(Value::Null),
        with(json!({"scope": "all", "origin": SITE})),
        with(json!({"scope": "site_writes"})),
        with(json!({"origin": SITE})),
        with(json!({"scope": "site_writes", "origin": format!("{SITE}/path")})),
        with(json!({"scope": "site_writes", "origin": format!("{SITE}/")})),
        with(json!({"scope": "site_writes", "origin": "http://user:pw@example.com"})),
        with(json!({"scope": "site_writes", "origin": "ftp://example.com"})),
        with(json!({"scope": "site_writes", "origin": "https://unlisted.example"})),
        with(
            json!({"scope": "site_writes", "origin": format!("https://{}.example", "a".repeat(300))}),
        ),
        with(json!({"scope": "site_writes", "origin": 5})),
        with(json!({"scope": "site_writes", "origin": SITE, "extra": true})),
        {
            let mut summary = write(SITE);
            summary["risk"] = json!("credential");
            summary
        },
        {
            let mut summary = write(SITE);
            summary["action"] = json!("fill");
            summary
        },
        {
            let mut summary = write(SITE);
            summary["action"] = json!("handoff");
            summary
        },
        {
            let mut summary = write(SITE);
            summary["value"] = json!({"kind": "secret", "length": 8});
            summary
        },
        {
            let mut summary = write(SITE);
            summary["application"] = json!("fixture-app");
            summary
        },
    ];
    for summary in &bad {
        assert_eq!(fx.post(summary).code, 400, "{summary}");
    }
    assert_eq!(
        fx.dialogs(),
        0,
        "a refused summary never reaches the dialog"
    );
    assert_eq!(fx.decide(SERVER_A, &write(SITE)).1["status"], "approved");
    let mut public = write(SITE);
    public["value"] = json!({"kind": "public", "length": 3, "preview": "abc"});
    assert_eq!(
        fx.post(&public).code,
        201,
        "a public value does not disqualify the field"
    );
}

// --- standing site grants ---------------------------------------------------

// Replaces "the approval dialog offers the standing-grant item only for
// grant-eligible browser summaries, and only that item creates a grant".
#[test]
fn only_the_offered_site_item_creates_a_grant() {
    let fx = Fixture::new();
    fx.fallback(Some("approve"));
    let (_, once, dialogs) = fx.decide(SERVER_A, &write(SITE));
    assert_eq!((dialogs, once["status"].as_str()), (1, Some("approved")));
    assert!(once.get("granted").is_none(), "Approve once is not a grant");
    assert_eq!(fx.last_dialog().items.len(), 3);
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "the first approval created nothing"
    );
    // Without the field, for credentials and for a native action: two items.
    let mut credential = click(SITE);
    credential["risk"] = json!("credential");
    for summary in [click(SITE), credential.clone(), desktop()] {
        assert_eq!(fx.dialogs_for(&summary), 1);
        assert_eq!(fx.last_dialog().items.len(), 2, "{summary}");
    }
    // Deny, Escape and anything that is not the offered id create nothing.
    for answer in [None, Some("deny"), Some("allow-site (copy)"), Some("Allow")] {
        fx.fallback(answer);
        let (_, denied, _) = fx.decide(SERVER_A, &write(SITE));
        assert_eq!(denied["status"], "denied");
        assert!(denied.get("granted").is_none());
    }
    // The shim cannot pick an item that was not offered.
    fx.fallback(Some("allow-site"));
    for summary in [click(SITE), credential] {
        assert_eq!(fx.decide(SERVER_A, &summary).1["status"], "denied");
    }
    assert!(grants(&fx.context).is_empty());
    fx.fallback(Some("approve"));
    assert_eq!(fx.dialogs_for(&write(SITE)), 1, "no grant exists yet");
    // The site item approves this request and creates the grant.
    fx.fallback(Some("allow-site"));
    let (made, reply, dialogs) = fx.decide(SERVER_A, &write(SITE));
    assert_eq!((dialogs, made.status()), (1, "pending"));
    assert_eq!(
        (reply["status"].as_str(), reply["granted"].as_str()),
        (Some("approved"), Some("site_writes"))
    );
    assert_eq!(get(&fx.creds, &made.id)["granted"], "site_writes");
    let (code, consumed) = http(&fx.creds, "DELETE", &item(&made.id), None);
    assert_eq!(code, 200);
    assert_eq!(
        (
            consumed["status"].as_str(),
            consumed["consumed_now"].as_bool(),
            consumed["granted"].as_str()
        ),
        (Some("consumed"), Some(true), Some("site_writes"))
    );
    assert!(!consume(&fx.creds, &made.id).1);
}

// Replaces "a site grant approves later eligible requests at POST time
// without a dialog, for the same server and destination origin only".
#[test]
fn a_grant_approves_at_post_time_for_the_same_server_and_destination_only() {
    let fx = Fixture::new();
    fx.give_grant(SERVER_A, SITE);
    assert_eq!(fx.dialogs(), 1);
    let (second, _, dialogs) = fx.decide(SERVER_A, &write(SITE));
    assert_eq!(
        (second.code, second.status(), dialogs),
        (201, "approved", 0),
        "inside the POST reply"
    );
    assert_eq!(second.body["granted"], "site_writes");
    let got = get(&fx.creds, &second.id);
    assert_eq!(
        (got["status"].as_str(), got["granted"].as_str()),
        (Some("approved"), Some("site_writes"))
    );
    assert_eq!(
        consume(&fx.creds, &second.id),
        ("consumed".to_owned(), true)
    );
    assert!(
        !consume(&fx.creds, &second.id).1,
        "one-shot consume is unchanged"
    );
    // A click or key press that submits a real form is covered like a held request.
    for action in ["click", "press"] {
        let mut summary = write(SITE);
        summary["action"] = json!(action);
        let (posted, _, dialogs) = fx.decide(SERVER_A, &summary);
        assert_eq!(
            (dialogs, posted.status(), posted.body["granted"].as_str()),
            (0, "approved", Some("site_writes"))
        );
    }
    // Everything that is not covered asks as before.
    let mut credential = click(SITE);
    credential["risk"] = json!("credential");
    let mut elsewhere = write(SITE);
    elsewhere["grant"]["origin"] = json!(OTHER_SITE);
    assert_eq!(fx.dialogs_for(&click(SITE)), 1, "no grant field");
    assert_eq!(fx.dialogs_for(&credential), 1, "credentials");
    assert_eq!(fx.decide(SERVER_B, &write(SITE)).2, 1, "another AI server");
    assert_eq!(fx.dialogs_for(&write(OTHER_SITE)), 1, "another origin");
    assert_eq!(
        fx.dialogs_for(&elsewhere),
        1,
        "a destination without a grant"
    );
    let mut unlisted = write(SITE);
    unlisted["grant"]["origin"] = json!("https://unlisted.example");
    assert_eq!(fx.post(&unlisted).code, 400, "not an allowed origin");
    // The grant is keyed on the destination: a page on another allowed
    // origin writing to the granted one is covered.
    let mut api = write(OTHER_SITE);
    api["grant"]["origin"] = json!(SITE);
    let (posted, _, dialogs) = fx.decide(SERVER_A, &api);
    assert_eq!((dialogs, posted.status()), (0, "approved"));
}

// Replaces "a request queued behind the dialog is approved without a second
// dialog once the grant exists".
#[test]
fn a_request_queued_behind_the_dialog_is_covered_by_the_grant_it_creates() {
    let fx = Fixture::new();
    let hold = fx.hold(false);
    fx.fallback(Some("allow-site"));
    let first = fx.post(&write(SITE));
    let queued = fx.post(&write(SITE));
    let other = fx.post(&write(OTHER_SITE));
    assert_eq!(
        [first.status(), queued.status(), other.status()],
        ["pending"; 3]
    );
    fx.wait_dialogs(1);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(fx.dialogs(), 1, "one dialog at a time");
    hold.send(Some("allow-site")).unwrap();
    for id in [&first.id, &queued.id] {
        let reply = fx.settle(id);
        assert_eq!(
            (reply["status"].as_str(), reply["granted"].as_str()),
            (Some("approved"), Some("site_writes"))
        );
    }
    let third = fx.settle(&other.id);
    fx.flush();
    assert_eq!(fx.dialogs(), 2, "another origin still needs its own dialog");
    assert_eq!(third["granted"], "site_writes");
}

// Replaces "site grants end on settings, emergency stop, folder and trust
// changes, by the clock and from the panel".
#[test]
fn grants_end_with_every_revocation_by_the_clock_and_from_the_panel() {
    let fx = Fixture::new();
    // Settings (`policy` revokes for a setting that matters).
    fx.give_grant(SERVER_A, SITE);
    assert!(fx.covered());
    assert_eq!(grants(&fx.context).len(), 1);
    fx.set("operationMode", json!("ask"));
    revoke(&fx.context, Revocation::Config);
    assert_eq!(fx.logs("site grants cleared (1)").len(), 1);
    assert!(grants(&fx.context).is_empty());
    let fx = Fixture {
        creds: credentials(&fx.context, EPOCH_2).unwrap(),
        ..fx
    };
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "a settings change ends the grant"
    );
    // Emergency stop and resume (`control` revokes and reports stopped).
    fx.give_grant(SERVER_A, SITE);
    let stale = fx.creds.clone();
    fx.gate.stopped.store(true, Ordering::SeqCst);
    revoke(&fx.context, Revocation::EmergencyStop);
    assert!(fx.refused(&stale), "revoked credentials");
    assert!(
        credentials(&fx.context, EPOCH).is_none(),
        "nothing is published while stopped"
    );
    fx.gate.stopped.store(false, Ordering::SeqCst);
    revoke(&fx.context, Revocation::EmergencyStop);
    let fx = Fixture {
        creds: credentials(&fx.context, EPOCH).unwrap(),
        ..fx
    };
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "a grant never survives an emergency stop"
    );
    // Workspace folders and trust.
    fx.give_grant(SERVER_A, SITE);
    fx.set_folders(&["/workspace", "/second"]);
    let fx = Fixture {
        creds: credentials(&fx.context, EPOCH_2).unwrap(),
        ..fx
    };
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "a workspace change ends the grant"
    );
    fx.give_grant(SERVER_A, SITE);
    fx.set_trusted(false);
    fx.set_trusted(true);
    let fx = Fixture {
        creds: credentials(&fx.context, EPOCH).unwrap(),
        ..fx
    };
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "a trust change ends the grant"
    );
    // Expiry: a use does not extend the 30 minutes. Tickets live 60 seconds,
    // so each step posts a fresh one.
    fx.give_grant(SERVER_A, SITE);
    fx.advance(29 * 60_000);
    assert!(fx.covered(), "still live after 29 minutes");
    fx.advance(2 * 60_000);
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "gone after 31 minutes, although used at minute 29"
    );
    assert!(grants(&fx.context).is_empty());
    assert_eq!(fx.logs("site grant ended: https://example.com").len(), 1);
    // Panel revoke: the grant ends, and so does what it approved but nobody consumed.
    fx.give_grant(SERVER_A, SITE);
    let (unconsumed, _, _) = fx.decide(SERVER_A, &write(SITE));
    assert_eq!(unconsumed.status(), "approved");
    let listed = grants(&fx.context);
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].origin.as_str(), listed[0].uses), (SITE, 2));
    assert!(revoke_grant(&fx.context, &listed[0].id));
    assert!(grants(&fx.context).is_empty());
    assert_eq!(fx.logs("site grant revoked (panel)").len(), 1);
    assert_eq!(
        get(&fx.creds, &unconsumed.id)["status"],
        "invalidated",
        "an unconsumed approval cannot outlive its grant"
    );
    assert_eq!(fx.dialogs_for(&write(SITE)), 1);
    // An id the broker does not know, and values that are not ids.
    assert!(!revoke_grant(&fx.context, &new_id()));
    assert!(!revoke_grant(&fx.context, &listed[0].id), "already ended");
    for id in ["not-a-uuid", "", "42"] {
        assert!(!revoke_grant(&fx.context, id));
    }
}

// Replaces "a grant whose origin is no longer allowed ends even without a
// revoke".
#[test]
fn a_grant_whose_origin_is_no_longer_allowed_ends_without_a_revoke() {
    // The origin list shrinks and nobody calls `revoke`: the broker re-reads
    // the settings with the change itself.
    let fx = Fixture::new();
    fx.give_grant(SERVER_A, SITE);
    assert_eq!(grants(&fx.context).len(), 1);
    fx.set("browserOrigins", json!([OTHER_SITE]));
    assert!(grants(&fx.context).is_empty());
    assert_eq!(fx.logs("site grant ended: https://example.com").len(), 1);
    fx.set("browserOrigins", json!([SITE, OTHER_SITE]));
    assert_eq!(
        fx.dialogs_for(&write(SITE)),
        1,
        "it stays ended when the origin is allowed again"
    );

    // Tickets for that origin end as well; others and the credentials stay.
    let fx = Fixture::new();
    fx.give_grant(SERVER_A, SITE);
    let (by_grant, _, _) = fx.decide(SERVER_A, &write(SITE));
    fx.fallback(Some("approve"));
    let (elsewhere, _, _) = fx.decide(SERVER_A, &click(OTHER_SITE));
    fx.set("browserOrigins", json!([OTHER_SITE]));
    assert!(available(&fx.context), "the credentials stay valid");
    assert!(grants(&fx.context).is_empty());
    assert_eq!(
        consume(&fx.creds, &by_grant.id),
        ("invalidated".to_owned(), false)
    );
    assert_eq!(
        consume(&fx.creds, &elsewhere.id),
        ("consumed".to_owned(), true)
    );
    assert_eq!(fx.post(&write(SITE)).code, 400);
}

// Replaces "site grants evict the oldest scope at the cap and an explicit
// revoke affects only its own tickets".
#[test]
fn grants_evict_the_oldest_at_the_cap_and_a_revoke_affects_only_its_own_tickets() {
    let origins: Vec<String> = (0..17)
        .map(|index| format!("https://scope-{index}.example"))
        .collect();
    let fx = Fixture::with(Setup::default(), |fake| {
        fake.declare("browserOrigins", json!(origins));
    });
    let tickets: Vec<_> = origins
        .iter()
        .map(|origin| fx.give_grant(SERVER_A, origin))
        .collect();
    let listed = grants(&fx.context);
    assert_eq!(
        listed
            .iter()
            .map(|grant| grant.origin.as_str())
            .collect::<Vec<_>>(),
        origins[1..].iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert!(listed.iter().all(|grant| grant.uses == 1));
    assert_eq!(get(&fx.creds, &tickets[0].id)["status"], "approved");
    assert_eq!(
        fx.dialogs_for(&write(&origins[0])),
        1,
        "the evicted scope asks again"
    );

    assert!(revoke_grant(&fx.context, &listed[0].id));
    assert_eq!(
        consume(&fx.creds, &tickets[1].id),
        ("invalidated".to_owned(), false)
    );
    for ticket in [&tickets[0], &tickets[2]] {
        assert_eq!(
            consume(&fx.creds, &ticket.id),
            ("consumed".to_owned(), true)
        );
    }
}

// Replaces "each auto-approval and grant change is logged to the output
// channel and published to the panel".
#[test]
fn grant_changes_are_logged_and_reported_to_the_panel() {
    let fx = Fixture::new();
    fx.give_grant(SERVER_A, SITE);
    assert_eq!(
        fx.logs("site grant created: https://example.com for server 11111111 (30 min")
            .len(),
        1
    );
    assert_eq!(fx.grant_events.load(Ordering::SeqCst), 1);
    let (a, _, _) = fx.decide(SERVER_A, &write(SITE));
    let (b, _, _) = fx.decide(SERVER_A, &write(SITE));
    assert_eq!([a.status(), b.status()], ["approved", "approved"]);
    let lines = fx.logs("approved by site grant");
    assert_eq!(
        lines.len(),
        2,
        "one line per auto-approval, none for the dialog that created the grant"
    );
    assert_eq!(
        lines[0],
        format!(
            "approval {} approved by site grant https://example.com (send_request, server 11111111, use 2, 30 min left)",
            a.id
        )
    );
    assert!(lines[1].contains("use 3,"));
    assert_eq!(fx.grant_events.load(Ordering::SeqCst), 3);
    let listed = grants(&fx.context);
    let grant = listed[0].to_json();
    assert_eq!(
        grant["uses"], 3,
        "the creating request and both auto-approvals"
    );
    assert_eq!(
        grant["expires_at"].as_i64().unwrap() - grant["created_at"].as_i64().unwrap(),
        30 * 60_000
    );
    assert_eq!(
        (grant["origin"].as_str(), grant["scope"].as_str()),
        (Some(SITE), Some("site_writes"))
    );
    assert!(Uuid::parse_str(grant["id"].as_str().unwrap()).is_ok());
    let mut keys: Vec<_> = grant
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["created_at", "expires_at", "id", "origin", "scope", "uses"]
    );
    // A second grant for the same server and origin replaces the first.
    fx.give_grant(SERVER_A, SITE);
    assert_eq!(grants(&fx.context).len(), 1);
    fx.give_grant(SERVER_B, SITE);
    fx.give_grant(SERVER_A, OTHER_SITE);
    assert_eq!(grants(&fx.context).len(), 3);
    let before = fx.grant_events.load(Ordering::SeqCst);
    shutdown(&fx.context);
    assert_eq!(
        fx.logs("site grants cleared (3)").len(),
        1,
        "shutdown ends every grant"
    );
    assert_eq!(fx.grant_events.load(Ordering::SeqCst), before + 1);
    // Nothing that was logged or debug-printed carries the token.
    assert!(
        fx.fake
            .logs()
            .iter()
            .all(|line| !line.contains(&fx.creds.token))
    );
    assert!(!format!("{:?}", fx.creds).contains(&fx.creds.token));
}

// Replaces "approval and standing grants work for unregistered sites with
// All URLs, and narrow immediately when it is off".
#[test]
fn all_urls_allows_unregistered_sites_and_narrows_at_once_when_turned_off() {
    let fx = Fixture::with(Setup::default(), |fake| {
        fake.declare("allowAllBrowserOrigins", json!(true))
            .declare("browserOrigins", json!([]));
    });
    fx.give_grant(SERVER_A, OTHER_SITE);
    let (covered, _, _) = fx.decide(SERVER_A, &write(OTHER_SITE));
    assert_eq!(
        (covered.status(), covered.body["granted"].as_str()),
        ("approved", Some("site_writes"))
    );
    assert_eq!(fx.post(&click("file:///private")).code, 400);
    fx.set("allowAllBrowserOrigins", json!(false));
    assert_eq!(fx.post(&write(OTHER_SITE)).code, 400);
    assert!(grants(&fx.context).is_empty());
}

// --- host conflict ----------------------------------------------------------

// Replaces "Ask broker is withheld when physical native control targets the
// VS Code host" and "Ask broker is withheld when a semantic-only native
// target is the VS Code host" (the broker's half: no credentials).
#[test]
fn no_approval_is_offered_when_the_target_can_operate_the_vs_code_host() {
    let host_target = |fake: &FakeVsCode| {
        fake.declare("desktopAppId", json!("host-app"))
            .declare("desktopAppPath", json!("/vscode/code"));
    };
    let fx = Fixture::unpublished(Setup::default(), host_target);
    assert!(
        credentials(&fx.context, EPOCH).is_none(),
        "the one-shot capability is withheld"
    );
    assert!(!available(&fx.context));
    // The well-known host application ids conflict whatever the path says.
    let by_id = Fixture::unpublished(Setup::default(), |fake| {
        fake.declare("desktopAppId", json!("com.microsoft.VSCode"))
            .declare("desktopAppPath", json!("/Applications/Elsewhere.app"));
    });
    assert!(credentials(&by_id.context, EPOCH).is_none());
    // All applications includes the host.
    let all = Fixture::unpublished(Setup::default(), |fake| {
        fake.declare("allowAllApplications", json!(true));
    });
    assert!(credentials(&all.context, EPOCH).is_none());
    // A remote extension host cannot identify the target.
    let remote = Fixture::unpublished(
        Setup {
            remote: true,
            ..Setup::default()
        },
        |_| {},
    );
    assert!(
        credentials(&remote.context, EPOCH).is_none(),
        "remote target identity is unknown"
    );
    // A browser-only workspace and another application keep the broker.
    let browser = Fixture::unpublished(Setup::default(), |fake| {
        fake.declare("desktopAppId", json!(""))
            .declare("desktopAppPath", json!(""));
    });
    assert!(credentials(&browser.context, EPOCH).is_some());
    let other = Fixture::unpublished(Setup::default(), |_| {});
    assert!(credentials(&other.context, EPOCH).is_some());
}

// --- forging and replaying --------------------------------------------------

// Acceptance: another local process cannot forge or replay an approval.
#[test]
fn another_local_process_cannot_forge_or_replay_an_approval() {
    let fx = Fixture::new();
    fx.fallback(Some("approve"));
    let (approved, _, _) = fx.decide(SERVER_A, &click(SITE));
    let forbidden = (403, json!({"error": "forbidden"}));
    let route = item(&approved.id);
    let url = fx.creds.url.as_str();
    let try_token = |token: &str| http_raw(url, token, "DELETE", &route, None, "").unwrap();
    // Wrong token: another token of the right shape, a prefix, a longer one,
    // the right one with one character changed, and none.
    let mut flipped = fx.creds.token.clone().into_bytes();
    flipped[42] = if flipped[42] == b'A' { b'B' } else { b'A' };
    for token in [
        Token::generate().expose().to_owned(),
        fx.creds.token[..42].to_owned(),
        format!("{}A", fx.creds.token),
        String::from_utf8(flipped).unwrap(),
        String::new(),
    ] {
        assert_eq!(try_token(&token), forbidden, "{} characters", token.len());
    }
    // A browser page on this machine (it sends an Origin) and DNS rebinding
    // (another Host) are refused even with the token.
    assert_eq!(
        http_raw(
            url,
            &fx.creds.token,
            "DELETE",
            &route,
            None,
            "Origin: https://example.com\r\n"
        )
        .unwrap(),
        forbidden
    );
    let address: SocketAddr = url.strip_prefix("http://").unwrap().parse().unwrap();
    let mut rebound = TcpStream::connect(address).unwrap();
    write!(
        rebound,
        "DELETE {route} HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {}\r\n\r\n",
        address.port(),
        fx.creds.token
    )
    .unwrap();
    let mut answer = String::new();
    rebound.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
    assert_eq!(
        fx.status_of(&approved.id),
        Some("approved"),
        "none of that consumed the ticket"
    );

    // The token of another window (another broker) is not this one's.
    let other = Fixture::new();
    assert_ne!(other.creds.token, fx.creds.token);
    assert_ne!(other.creds.url, fx.creds.url);
    assert_eq!(try_token(&other.creds.token), forbidden);

    // Wrong epoch: the right token cannot open a request for another epoch,
    // and a ticket of another epoch cannot be consumed.
    let stale = fx.payload(&new_id(), SERVER_A, EPOCH_2, &click(SITE), 60_000);
    assert_eq!(http(&fx.creds, "POST", "/v1/requests", Some(&stale)).0, 409);

    // Replay: the approved ticket is consumed once. Repeating the DELETE,
    // repeating the POST and reusing the id for another operation all fail.
    assert_eq!(
        consume(&fx.creds, &approved.id),
        ("consumed".to_owned(), true)
    );
    assert_eq!(
        consume(&fx.creds, &approved.id),
        ("consumed".to_owned(), false)
    );
    let replay = json!({
        "v": 1, "request_id": approved.id, "server_id": SERVER_A, "control_epoch": EPOCH,
        "binding": "d".repeat(64), "expires_at": fx.now() + 60_000, "summary": click(SITE),
    });
    let (code, body) = http(&fx.creds, "POST", "/v1/requests", Some(&replay.to_string()));
    assert_eq!(
        (code, body["status"].as_str()),
        (200, Some("consumed")),
        "the tombstone answers"
    );
    let mut rebind = replay.clone();
    rebind["binding"] = json!("f".repeat(64));
    assert_eq!(
        http(&fx.creds, "POST", "/v1/requests", Some(&rebind.to_string())).0,
        409
    );
    assert_eq!(fx.dialogs(), 1, "no replay reached a dialog");

    // After a revocation the old token is as good as a wrong one, and the
    // new token does not revive the old ticket.
    let (second, _, _) = fx.decide(SERVER_A, &click(SITE));
    let old = fx.creds.clone();
    revoke(&fx.context, Revocation::Config);
    assert_eq!(try_token(&old.token), forbidden);
    let new = credentials(&fx.context, EPOCH).unwrap();
    assert_ne!(new.token, old.token);
    assert_eq!(consume(&new, &second.id), ("invalidated".to_owned(), false));
    assert_eq!(consume(&new, &approved.id), ("consumed".to_owned(), false));
}

// --- revocation and publication ---------------------------------------------

// Replaces "native VSIX never publishes credentials before the rotation
// acknowledgment": rotation and publication are one critical section each.
#[test]
fn publication_follows_the_gate_and_every_revocation_replaces_the_token() {
    let fx = Fixture::unpublished(Setup::default(), |_| {});
    assert!(
        !available(&fx.context),
        "nothing is available before the first publication"
    );
    assert!(credentials(&fx.context, "not-an-epoch").is_none());
    let first = credentials(&fx.context, EPOCH).unwrap();
    assert!(first.url.starts_with("http://127.0.0.1:"));
    assert_eq!(first.token.len(), 43);
    assert_eq!(
        first.env().map(|(name, _)| name),
        [
            "ADL_APPROVAL_URL",
            "ADL_APPROVAL_TOKEN",
            "ADL_APPROVAL_EPOCH"
        ]
    );
    assert_eq!(
        credentials(&fx.context, EPOCH),
        Some(first.clone()),
        "stable across reads"
    );
    assert!(available(&fx.context));
    // Publishing another epoch revokes what the previous one published.
    let fx = Fixture {
        creds: first.clone(),
        ..fx
    };
    fx.fallback(Some("approve"));
    let (ticket, _, _) = fx.decide(SERVER_A, &click(SITE));
    let second = credentials(&fx.context, EPOCH_2).unwrap();
    assert_eq!(second.url, first.url);
    assert_ne!(second.token, first.token);
    assert!(fx.refused(&first));
    assert_eq!(
        consume(&second, &ticket.id),
        ("invalidated".to_owned(), false)
    );
    // Revoked: unavailable until published again, then with a new token.
    revoke(&fx.context, Revocation::Config);
    assert!(!available(&fx.context));
    assert!(fx.refused(&second));
    let third = credentials(&fx.context, EPOCH_2).unwrap();
    assert_ne!(third.token, second.token);
    assert!(!fx.refused(&third));
    // No gate, no publication.
    let bare = FakeVsCode::new();
    let context = bare.context();
    start(&context);
    assert!(credentials(&context, EPOCH).is_none());
    // Not started (or the listener could not be bound): nothing either.
    let idle = FakeVsCode::new().context();
    probe_gate(&idle);
    assert!(credentials(&idle, EPOCH).is_none());
    revoke(&idle, Revocation::Config);
    shutdown(&idle);
}

// Revocations and publications from different threads: whatever the order,
// only the credentials of the last publication after the last revocation
// work, and every request gets a definite answer.
#[test]
fn concurrent_revocation_and_publication_never_leave_a_stale_token_valid() {
    let fx = Fixture::new();
    let published = Arc::new(Mutex::new(vec![fx.creds.clone()]));
    let stop = Arc::new(AtomicBool::new(false));
    let publisher = {
        let (context, published, stop) = (
            Arc::clone(&fx.context),
            Arc::clone(&published),
            Arc::clone(&stop),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if let Some(creds) = credentials(&context, EPOCH) {
                    published.lock().unwrap().push(creds);
                }
            }
        })
    };
    let answers = Arc::new(AtomicUsize::new(0));
    let caller = {
        let (published, stop, answers) = (
            Arc::clone(&published),
            Arc::clone(&stop),
            Arc::clone(&answers),
        );
        thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let creds = published.lock().unwrap().last().cloned().unwrap();
                let (status, _) = http(&creds, "GET", &item(&new_id()), None);
                assert!(matches!(status, 403 | 404), "{status}");
                answers.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
            }
        })
    };
    let until = Instant::now() + WAIT;
    let mut revocations = 0;
    while revocations < 300 || answers.load(Ordering::SeqCst) < 20 {
        revoke(&fx.context, Revocation::Config);
        revocations += 1;
        assert!(Instant::now() < until, "requests stopped being answered");
        if revocations >= 300 {
            thread::sleep(Duration::from_millis(1));
        }
    }
    stop.store(true, Ordering::SeqCst);
    publisher.join().unwrap();
    caller.join().unwrap();
    revoke(&fx.context, Revocation::Config);
    let last = credentials(&fx.context, EPOCH).unwrap();
    let mut tokens: Vec<String> = published
        .lock()
        .unwrap()
        .iter()
        .map(|creds| creds.token.clone())
        .collect();
    tokens.sort();
    tokens.dedup();
    assert!(tokens.len() > 1, "the race happened");
    assert!(!tokens.contains(&last.token));
    assert!(!fx.refused(&last));
    for token in tokens {
        let stale = Credentials {
            token,
            ..last.clone()
        };
        assert!(fx.refused(&stale));
    }
}

// --- the crossing matrix ----------------------------------------------------
//
// Rows: what revokes. Columns: what is in flight at that moment. Each cell is
// one test (`crossing!`). In every cell the old credentials are refused, no
// grant is left, the ticket in flight can never be consumed, an answer that
// crosses the revocation is ignored, and a later publication revives nothing.
//
// | revocation \ in flight | published | queued | modal: approve | modal: site | approved | approved by grant | grant | consumed |
// |---|---|---|---|---|---|---|---|---|
// | settings change        | x | x | x | x | x | x | x | x |
// | emergency stop         | x | x | x | x | x | x | x | x |
// | folder change          | x | x | x | x | x | x | x | x |
// | trust change           | x | x | x | x | x | x | x | x |
// | host conflict          | x | x | x | x | x | x | x | x |
// | shutdown               | x | x | x | x | x | x | x | x |
// | restart                | x | x | x | x | x | x | x | x |
//
// Further crossings have their own tests above and below: expiry x modal
// answer, server cancel x modal answer, panel grant revoke x tickets,
// publication of another epoch x tickets, concurrent revocation x
// publication, concurrent revocation x modal answer.

#[derive(Clone, Copy, Debug, PartialEq)]
enum Revokes {
    /// `policy` revokes for a setting that matters.
    Settings,
    /// `control` stops operations and revokes.
    EmergencyStop,
    Folders,
    Trust,
    /// The configured target becomes the VS Code host itself.
    HostConflict,
    Shutdown,
    /// `control` revokes what the previous sidecar handed out.
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum InFlight {
    /// Credentials only.
    Published,
    /// A pending ticket waiting behind another ticket's modal.
    Queued,
    /// The ticket's modal is open; "approve" crosses the revocation.
    ModalApprove,
    /// The ticket's modal is open; the site item crosses the revocation.
    ModalSite,
    /// Approved once, not consumed.
    Approved,
    /// Approved by a standing grant, not consumed.
    ApprovedByGrant,
    /// A live standing grant.
    Grant,
    /// Already consumed.
    Consumed,
}

impl Fixture {
    fn revoke_by(&self, row: Revokes) {
        match row {
            Revokes::Settings => {
                self.set(
                    "browserOrigins",
                    json!([SITE, OTHER_SITE, "https://third.example"]),
                );
                revoke(&self.context, Revocation::Config);
            }
            Revokes::EmergencyStop => {
                self.gate.stopped.store(true, Ordering::SeqCst);
                revoke(&self.context, Revocation::EmergencyStop);
            }
            Revokes::Folders => self.set_folders(&["/elsewhere"]),
            Revokes::Trust => self.set_trusted(false),
            Revokes::HostConflict => {
                self.set("desktopAppId", json!("host-app"));
                self.set("desktopAppPath", json!("/vscode/code"));
            }
            Revokes::Shutdown => shutdown(&self.context),
            Revokes::Restart => revoke(&self.context, Revocation::Restart),
        }
    }

    /// Undoes what keeps the approval host from being offered, and publishes
    /// for a new epoch. `None` after shutdown.
    fn recover(&self, row: Revokes) -> Option<Credentials> {
        match row {
            Revokes::EmergencyStop => {
                assert!(credentials(&self.context, EPOCH_2).is_none(), "stopped");
                self.gate.stopped.store(false, Ordering::SeqCst);
            }
            Revokes::Trust => {
                assert!(credentials(&self.context, EPOCH_2).is_none(), "untrusted");
                self.set_trusted(true);
            }
            Revokes::HostConflict => {
                assert!(
                    credentials(&self.context, EPOCH_2).is_none(),
                    "host conflict"
                );
                self.set("desktopAppId", json!("fixture-app"));
                self.set("desktopAppPath", json!("/Applications/fixture-app.app"));
            }
            Revokes::Shutdown => {
                assert!(credentials(&self.context, EPOCH_2).is_none(), "shut down");
                return None;
            }
            Revokes::Settings | Revokes::Folders | Revokes::Restart => {}
        }
        Some(credentials(&self.context, EPOCH_2).expect("published again"))
    }
}

fn crossing(row: Revokes, column: InFlight) {
    let fx = Fixture::new();
    let mut hold = None;
    let mut crossing_answer = None;
    let mut dialogs = 0;
    let ticket = match column {
        InFlight::Published => None,
        InFlight::Queued => {
            hold = Some(fx.hold(true));
            fx.post(&click(SITE));
            fx.wait_dialogs(1);
            crossing_answer = Some("approve");
            dialogs = 1;
            Some(fx.post(&write(SITE)).id)
        }
        InFlight::ModalApprove | InFlight::ModalSite => {
            hold = Some(fx.hold(true));
            let posted = fx.post(&write(SITE));
            fx.wait_dialogs(1);
            crossing_answer = Some(if column == InFlight::ModalSite {
                "allow-site"
            } else {
                "approve"
            });
            dialogs = 1;
            Some(posted.id)
        }
        InFlight::Approved => {
            fx.fallback(Some("approve"));
            let (posted, reply, _) = fx.decide(SERVER_A, &write(SITE));
            assert_eq!(reply["status"], "approved");
            fx.fallback(None);
            dialogs = 1;
            Some(posted.id)
        }
        InFlight::ApprovedByGrant => {
            fx.give_grant(SERVER_A, SITE);
            let (posted, _, _) = fx.decide(SERVER_A, &write(SITE));
            assert_eq!(posted.body["granted"], "site_writes");
            dialogs = 1;
            Some(posted.id)
        }
        InFlight::Grant => {
            let made = fx.give_grant(SERVER_A, SITE);
            assert!(consume(&fx.creds, &made.id).1);
            assert_eq!(grants(&fx.context).len(), 1);
            dialogs = 1;
            None
        }
        InFlight::Consumed => {
            fx.fallback(Some("approve"));
            let (posted, _, _) = fx.decide(SERVER_A, &click(SITE));
            assert_eq!(
                consume(&fx.creds, &posted.id),
                ("consumed".to_owned(), true)
            );
            fx.fallback(None);
            dialogs = 1;
            Some(posted.id)
        }
    };
    let old = fx.creds.clone();
    let created_before = fx.logs("site grant created").len();

    fx.revoke_by(row);

    // The revocation is complete when the call returns.
    assert!(!available(&fx.context));
    assert!(grants(&fx.context).is_empty());
    match http_raw(&old.url, &old.token, "GET", &item(&new_id()), None, "") {
        Ok((403, _)) => {}
        Err(_) if row == Revokes::Shutdown => {}
        other => panic!("the old credentials were answered with {other:?}"),
    }
    let expected = match column {
        InFlight::Consumed => "consumed",
        _ => "invalidated",
    };
    if let Some(id) = &ticket {
        assert_eq!(fx.status_of(id), Some(expected));
    }

    // The answer that was on its way arrives now.
    if let Some(hold) = hold {
        hold.send(crossing_answer).unwrap();
        fx.flush();
        assert_eq!(
            fx.modals.withdrawn.load(Ordering::SeqCst),
            1,
            "the open modal was withdrawn before its answer arrived"
        );
    }
    fx.flush();
    assert_eq!(
        fx.dialogs(),
        dialogs,
        "no dialog opened after the revocation"
    );
    if let Some(id) = &ticket {
        assert_eq!(
            fx.status_of(id),
            Some(expected),
            "the late answer changed nothing"
        );
    }
    assert!(grants(&fx.context).is_empty());
    assert_eq!(
        fx.logs("site grant created").len(),
        created_before,
        "no grant from a late answer"
    );

    // A later publication revives nothing.
    let Some(new) = fx.recover(row) else {
        // The port is closed (or, by now, another test's listener).
        assert!(matches!(
            http_raw(&old.url, &old.token, "GET", &item(&new_id()), None, ""),
            Err(_) | Ok((403, _))
        ));
        return;
    };
    assert_ne!(new.token, old.token);
    assert!(fx.refused(&old));
    if let Some(id) = &ticket {
        assert_eq!(consume(&new, id), (expected.to_owned(), false));
        assert_eq!(get(&new, id)["status"], expected);
    }
    // The new token does not make the old epoch acceptable.
    let stale = fx.payload(&new_id(), SERVER_A, EPOCH, &write(SITE), 60_000);
    assert_eq!(http(&new, "POST", "/v1/requests", Some(&stale)).0, 409);
    // What a grant covered asks again.
    let again = fx.post_as(&new, SERVER_A, &write(SITE));
    assert_eq!((again.code, again.status()), (201, "pending"));
    fx.flush();
    assert_eq!(fx.dialogs(), dialogs + 1);
}

macro_rules! crossing {
    ($($name:ident: $row:ident x $column:ident;)*) => {
        $(
            // Row and column of the crossing matrix above.
            #[test]
            fn $name() {
                crossing(Revokes::$row, InFlight::$column);
            }
        )*
    };
}

// The Settings row replaces "an approval from a dialog opened before a
// permission change cannot be consumed"; the EmergencyStop row replaces the
// approval half of "stop command and sidebar revoke definitions and explicit
// resume creates a fresh generation"; the Shutdown row replaces the
// deactivation half of "real native VSIX broker activation waits for
// rotation, revokes old tickets, and closes on deactivation".
crossing! {
    settings_change_x_published: Settings x Published;
    settings_change_x_queued: Settings x Queued;
    settings_change_x_modal_approve: Settings x ModalApprove;
    settings_change_x_modal_site: Settings x ModalSite;
    settings_change_x_approved: Settings x Approved;
    settings_change_x_approved_by_grant: Settings x ApprovedByGrant;
    settings_change_x_grant: Settings x Grant;
    settings_change_x_consumed: Settings x Consumed;
    emergency_stop_x_published: EmergencyStop x Published;
    emergency_stop_x_queued: EmergencyStop x Queued;
    emergency_stop_x_modal_approve: EmergencyStop x ModalApprove;
    emergency_stop_x_modal_site: EmergencyStop x ModalSite;
    emergency_stop_x_approved: EmergencyStop x Approved;
    emergency_stop_x_approved_by_grant: EmergencyStop x ApprovedByGrant;
    emergency_stop_x_grant: EmergencyStop x Grant;
    emergency_stop_x_consumed: EmergencyStop x Consumed;
    folder_change_x_published: Folders x Published;
    folder_change_x_queued: Folders x Queued;
    folder_change_x_modal_approve: Folders x ModalApprove;
    folder_change_x_modal_site: Folders x ModalSite;
    folder_change_x_approved: Folders x Approved;
    folder_change_x_approved_by_grant: Folders x ApprovedByGrant;
    folder_change_x_grant: Folders x Grant;
    folder_change_x_consumed: Folders x Consumed;
    trust_change_x_published: Trust x Published;
    trust_change_x_queued: Trust x Queued;
    trust_change_x_modal_approve: Trust x ModalApprove;
    trust_change_x_modal_site: Trust x ModalSite;
    trust_change_x_approved: Trust x Approved;
    trust_change_x_approved_by_grant: Trust x ApprovedByGrant;
    trust_change_x_grant: Trust x Grant;
    trust_change_x_consumed: Trust x Consumed;
    host_conflict_x_published: HostConflict x Published;
    host_conflict_x_queued: HostConflict x Queued;
    host_conflict_x_modal_approve: HostConflict x ModalApprove;
    host_conflict_x_modal_site: HostConflict x ModalSite;
    host_conflict_x_approved: HostConflict x Approved;
    host_conflict_x_approved_by_grant: HostConflict x ApprovedByGrant;
    host_conflict_x_grant: HostConflict x Grant;
    host_conflict_x_consumed: HostConflict x Consumed;
    shutdown_x_published: Shutdown x Published;
    shutdown_x_queued: Shutdown x Queued;
    shutdown_x_modal_approve: Shutdown x ModalApprove;
    shutdown_x_modal_site: Shutdown x ModalSite;
    shutdown_x_approved: Shutdown x Approved;
    shutdown_x_approved_by_grant: Shutdown x ApprovedByGrant;
    shutdown_x_grant: Shutdown x Grant;
    shutdown_x_consumed: Shutdown x Consumed;
    restart_x_published: Restart x Published;
    restart_x_queued: Restart x Queued;
    restart_x_modal_approve: Restart x ModalApprove;
    restart_x_modal_site: Restart x ModalSite;
    restart_x_approved: Restart x Approved;
    restart_x_approved_by_grant: Restart x ApprovedByGrant;
    restart_x_grant: Restart x Grant;
    restart_x_consumed: Restart x Consumed;
}

// Revocation x modal answer, the other order: the answer is applied first and
// the revocation follows before anyone consumes.
#[test]
fn an_answer_applied_just_before_the_revocation_is_revoked_with_it() {
    for answer in ["approve", "allow-site"] {
        let fx = Fixture::new();
        fx.answer(Script::Answer(Some(answer)));
        let (posted, reply, _) = fx.decide(SERVER_A, &write(SITE));
        assert_eq!(reply["status"], "approved");
        revoke(&fx.context, Revocation::Config);
        assert_eq!(fx.status_of(&posted.id), Some("invalidated"));
        assert!(grants(&fx.context).is_empty());
        let new = credentials(&fx.context, EPOCH).unwrap();
        assert_eq!(consume(&new, &posted.id), ("invalidated".to_owned(), false));
    }
}

// Revocation x modal answer on two threads: whichever wins, the ticket is
// never consumable afterwards and no grant survives.
#[test]
fn a_revocation_racing_the_modal_answer_always_wins() {
    for round in 0..40 {
        let fx = Fixture::new();
        let hold = fx.hold(true);
        let posted = fx.post(&write(SITE));
        fx.wait_dialogs(1);
        let answer = if round % 2 == 0 {
            "approve"
        } else {
            "allow-site"
        };
        let answering = thread::spawn(move || hold.send(Some(answer)).unwrap());
        revoke(&fx.context, Revocation::Config);
        answering.join().unwrap();
        fx.flush();
        assert_eq!(
            fx.status_of(&posted.id),
            Some("invalidated"),
            "round {round}"
        );
        assert!(grants(&fx.context).is_empty(), "round {round}");
        let new = credentials(&fx.context, EPOCH).unwrap();
        assert!(!consume(&new, &posted.id).1, "round {round}");
        let again = fx.post_as(&new, SERVER_A, &write(SITE));
        assert_eq!(
            again.status(),
            "pending",
            "round {round}: no grant covers it"
        );
    }
}

// Revocation x consume on two threads: the ticket is consumed at most once,
// and only with the credentials it was approved under.
#[test]
fn a_revocation_racing_the_consume_never_lets_both_succeed_later() {
    for round in 0..40 {
        let fx = Fixture::new();
        fx.fallback(Some("approve"));
        let (posted, _, _) = fx.decide(SERVER_A, &click(SITE));
        let consuming = {
            let (creds, id) = (fx.creds.clone(), posted.id.clone());
            thread::spawn(move || {
                http_raw(&creds.url, &creds.token, "DELETE", &item(&id), None, "").unwrap()
            })
        };
        revoke(&fx.context, Revocation::Config);
        let (status, body) = consuming.join().unwrap();
        let consumed = status == 200 && body["consumed_now"] == true;
        assert!(
            consumed || status == 403 || body["consumed_now"] == false,
            "round {round}: {status} {body}"
        );
        let expected = if consumed { "consumed" } else { "invalidated" };
        assert_eq!(fx.status_of(&posted.id), Some(expected), "round {round}");
        let new = credentials(&fx.context, EPOCH).unwrap();
        assert_eq!(
            consume(&new, &posted.id),
            (expected.to_owned(), false),
            "round {round}"
        );
    }
}

// A withdrawn modal (the shim honoured `$/cancel`) leaves the ticket
// invalidated, and the queue behind it is revoked with it.
#[test]
fn a_revocation_withdraws_the_open_modal_and_empties_the_queue() {
    let fx = Fixture::new();
    let _never = fx.hold(false);
    let open = fx.post(&click(SITE));
    let queued: Vec<_> = (0..3).map(|_| fx.post(&click(OTHER_SITE)).id).collect();
    fx.wait_dialogs(1);
    revoke(&fx.context, Revocation::Config);
    fx.flush();
    assert_eq!(fx.modals.withdrawn.load(Ordering::SeqCst), 1);
    assert_eq!(fx.dialogs(), 1, "the queued requests never reach a dialog");
    for id in queued.iter().chain([&open.id]) {
        assert_eq!(fx.status_of(id), Some("invalidated"));
    }
}
