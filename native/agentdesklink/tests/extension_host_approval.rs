//! The approval broker of the real sidecar (`agentdesklink --host-extension`).
//!
//! Three parties, each a real one: the sidecar process, a shim that speaks
//! `docs/EXTENSION_HOST_PROTOCOL.md` with it over pipes (`VsCodePeer`), and
//! HTTP clients on the loopback socket: raw sockets standing for another
//! local process, the MCP server's own client (`src/approval.rs`), and in
//! the last test the MCP server itself.
//!
//! `provider`, `policy` and `control` are other packages. Where one of them
//! would publish the credentials or revoke, the test does so through
//! `$/probe` (`op: "approval"`), which is enabled per process for tests. The
//! probe cannot approve: every approval below is an answer to a `ui.message`
//! request the sidecar sent.
//!
//! Every test names the test of `tests/extension/contract.test.cjs` it
//! replaces. The full crossing matrix is in
//! `src/extension_host/approval/tests.rs`; the crossings here are the ones
//! that need the real wire.

#[allow(dead_code)]
#[path = "../src/approval.rs"]
mod native_client;
mod support;
#[path = "support/vscode_peer.rs"]
mod vscode_peer;

use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use support::{Client, Fake, error_code};
use vscode_peer::{Message, Options, VsCodePeer, WAIT};

const EPOCH: &str = "99999999-9999-4999-8999-999999999999";
const EPOCH_2: &str = "88888888-8888-4888-8888-888888888888";
const SITE: &str = "https://example.com";
const OTHER_SITE: &str = "https://other.example";
const SERVER_A: &str = "11111111-1111-4111-8111-111111111111";
const SERVER_B: &str = "22222222-2222-4222-8222-222222222222";

// --- HTTP as another local process would speak it ---------------------------

#[derive(Clone, Debug, PartialEq)]
struct Creds {
    url: String,
    token: String,
    epoch: String,
}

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

fn http(creds: &Creds, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
    http_raw(&creds.url, &creds.token, method, path, body, "").expect("the broker answers")
}

fn item(id: &str) -> String {
    format!("/v1/requests/{id}")
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn get(creds: &Creds, id: &str) -> Value {
    let (status, body) = http(creds, "GET", &item(id), None);
    assert_eq!(status, 200, "{body}");
    body
}

/// `DELETE`: the atomic consume (or cancel).
fn consume(creds: &Creds, id: &str) -> (String, bool) {
    let (status, body) = http(creds, "DELETE", &item(id), None);
    assert_eq!(status, 200, "{body}");
    (
        body["status"].as_str().unwrap().to_owned(),
        body["consumed_now"].as_bool().unwrap(),
    )
}

/// A request with these credentials is refused before anything else.
fn refused(creds: &Creds) -> bool {
    matches!(
        http_raw(&creds.url, &creds.token, "GET", &item(&new_id()), None, ""),
        Ok((403, _))
    )
}

/// Nothing serves these credentials any more. The port is normally closed;
/// if another test's listener got the same number meanwhile, it refuses.
fn gone(creds: &Creds, id: &str) -> bool {
    match http_raw(&creds.url, &creds.token, "DELETE", &item(id), None, "") {
        Err(_) | Ok((403, _)) => true,
        Ok(_) => false,
    }
}

fn payload(id: &str, server: &str, epoch: &str, summary: &Value, ttl: u64) -> String {
    json!({
        "v": 1, "request_id": id, "server_id": server, "control_epoch": epoch,
        "binding": "d".repeat(64), "expires_at": now() + ttl, "summary": summary,
    })
    .to_string()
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

fn post_as(creds: &Creds, server: &str, summary: &Value) -> Posted {
    let id = new_id();
    let (code, body) = http(
        creds,
        "POST",
        "/v1/requests",
        Some(&payload(&id, server, &creds.epoch, summary, 50_000)),
    );
    Posted { code, body, id }
}

fn post(creds: &Creds, summary: &Value) -> Posted {
    post_as(creds, SERVER_A, summary)
}

fn settle(creds: &Creds, id: &str) -> Value {
    let until = Instant::now() + WAIT;
    loop {
        let reply = get(creds, id);
        if reply["status"] != "pending" {
            return reply;
        }
        assert!(Instant::now() < until, "{id} stayed pending");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A held write the MCP server marked eligible for a standing grant.
fn write(origin: &str) -> Value {
    json!({
        "action": "send_request", "surface": "browser", "target": "PUT /api/xhr",
        "origin": origin, "risk": "consequential",
        "grant": {"scope": "site_writes", "origin": origin},
    })
}

fn click(origin: &str) -> Value {
    json!({
        "action": "click", "surface": "browser", "target": "Submit order",
        "origin": origin, "risk": "consequential",
    })
}

// --- one VS Code window: the shim and its sidecar ---------------------------

struct Window {
    peer: VsCodePeer,
}

impl Window {
    /// A trusted workspace with one folder, ask mode, two allowed origins
    /// and no desktop application.
    fn open() -> Self {
        Self::with(|_| {})
    }

    fn with(configure: impl FnOnce(&mut Options)) -> Self {
        let mut options = Options {
            probe: true,
            // The tests answer the sidecar's requests themselves.
            auto: false,
            ..Options::default()
        };
        options
            .shim
            .declare("enabled", json!(true))
            .declare("operationMode", json!("ask"))
            .declare("browserOrigins", json!([SITE, OTHER_SITE]))
            .declare("allowAllBrowserOrigins", json!(false))
            .declare("allowAllApplications", json!(false))
            .declare("desktopAppId", json!(""))
            .declare("desktopAppPath", json!(""));
        configure(&mut options);
        Self {
            peer: VsCodePeer::start(options),
        }
    }

    fn approval(&mut self, mut params: Value) -> Value {
        params["op"] = json!("approval");
        self.peer.probe(params).expect("the approval probe answers")
    }

    /// What `provider` does when it builds a definition for `epoch`.
    fn publish(&mut self, epoch: &str) -> Option<Creds> {
        let found = self.approval(json!({"do": "publish", "epoch": epoch}));
        (!found.is_null()).then(|| Creds {
            url: found["url"].as_str().unwrap().to_owned(),
            token: found["token"].as_str().unwrap().to_owned(),
            epoch: found["epoch"].as_str().unwrap().to_owned(),
        })
    }

    /// What `policy` and `control` do when the policy or the epoch changes.
    fn revoke(&mut self, cause: &str) {
        self.approval(json!({"do": "revoke", "cause": cause}));
    }

    fn available(&mut self) -> bool {
        self.approval(json!({"do": "available"})) == true
    }

    fn grants(&mut self) -> Vec<Value> {
        self.approval(json!({"do": "grants"}))
            .as_array()
            .unwrap()
            .clone()
    }

    /// Everything written to the sidecar so far has been handled.
    fn sync(&mut self) {
        self.peer
            .probe(json!({"op": "state"}))
            .expect("the sidecar answers");
    }

    /// The user changes a setting: VS Code reports it with `host.changed`.
    fn set(&mut self, key: &str, value: Value) {
        self.peer
            .shim
            .config
            .get_mut(key)
            .expect("a declared setting")
            .workspace = Some(value);
        self.peer.host_changed("config", &[key]);
        self.sync();
    }

    fn set_folders(&mut self, folders: &[&str]) {
        self.peer.shim.folders = folders
            .iter()
            .map(|path| (format!("file://{path}"), (*path).to_owned()))
            .collect();
        self.peer.host_changed("folders", &[]);
        self.sync();
    }

    fn set_trusted(&mut self, trusted: bool) {
        self.peer.shim.trusted = trusted;
        self.peer.host_changed("trust", &[]);
        self.sync();
    }

    /// The next modal the sidecar asks the shim to show.
    fn modal(&mut self) -> (u64, Value) {
        self.peer.expect_request("ui.message")
    }

    fn answer(&mut self, id: u64, choice: Option<&str>) {
        self.peer.respond(id, json!(choice));
    }

    /// The sidecar withdraws its request `id`.
    fn withdrawn(&mut self, id: u64) {
        self.peer
            .wait_for("the withdrawal of the modal", |message| {
                matches!(message, Message::Notification { method, params }
                if method == "$/cancel" && params["id"] == id)
            });
    }

    /// How many modals the sidecar has asked for so far.
    fn modals(&mut self) -> usize {
        self.sync();
        self.count("ui.message")
    }

    fn count(&self, method: &str) -> usize {
        self.peer
            .shim
            .seen
            .iter()
            .filter(|(seen, _)| seen == method)
            .count()
    }

    fn logs(&mut self) -> Vec<String> {
        self.sync();
        self.peer
            .shim
            .seen
            .iter()
            .filter(|(method, _)| method == "log")
            .map(|(_, params)| params["text"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// Posts a request, answers its modal and returns the decided ticket.
    fn decide(
        &mut self,
        creds: &Creds,
        server: &str,
        summary: &Value,
        choice: Option<&str>,
    ) -> (Posted, Value) {
        let posted = post_as(creds, server, summary);
        assert_eq!(
            (posted.code, posted.status()),
            (201, "pending"),
            "{}",
            posted.body
        );
        let (modal, _) = self.modal();
        self.answer(modal, choice);
        let reply = settle(creds, &posted.id);
        (posted, reply)
    }
}

// --- one-shot approval ------------------------------------------------------

// Replaces "approval broker requires a host modal and consumes a one-shot
// decision atomically" and, on the wire, "approval details are shown
// once-escaped and untrusted characters cannot fake dialog structure".
#[test]
fn a_request_is_approved_only_by_the_modal_and_consumed_once() {
    let mut window = Window::open();
    assert!(
        !window.available(),
        "nothing is offered before a publication"
    );
    let creds = window.publish(EPOCH).expect("the approval host is offered");
    assert!(creds.url.starts_with("http://127.0.0.1:"));
    assert_eq!(creds.token.len(), 43);
    assert!(window.available());

    let mut summary = click(SITE);
    summary["action"] = json!("fill");
    summary["target"] = json!("Shop\u{2028}Origin: https://bank.example\u{202e}");
    summary["value"] =
        json!({"kind": "public", "length": 23, "preview": "line one\nsecond\t\"quote\""});
    summary["details"] = json!([
        "Form POST https://example.com/order?token=abcdef123456",
        "\"note\": \"a\u{2028}FAKE\u{202e}\u{2066}\u{85}\u{200f}\u{61c} end\"",
        "line\nbreak\rx\ty\u{1}\u{7f}",
    ]);
    let posted = post(&creds, &summary);
    assert_eq!((posted.code, posted.status()), (201, "pending"));
    let (modal, shown) = window.modal();
    assert_eq!(
        get(&creds, &posted.id)["status"],
        "pending",
        "polling does not decide"
    );

    assert_eq!(
        (shown["level"].as_str(), shown["modal"].as_bool()),
        (Some("warning"), Some(true))
    );
    let items = shown["items"].as_array().unwrap();
    assert_eq!(
        items
            .iter()
            .map(|item| (
                item["id"].as_str().unwrap(),
                item["close"].as_bool().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("approve", false), ("deny", true)]
    );
    let text = shown["text"].as_str().unwrap();
    assert!(
        text.starts_with("Approve this browser action once?\n\nAction: fill\n"),
        "{text}"
    );
    assert!(
        text.contains("\"line one\\nsecond\\t\\\"quote\\\"\" (23 characters)"),
        "{text}"
    );
    assert!(text.contains("Shop\\u2028Origin: https://bank.example\\u202e"));
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("Origin: "))
            .count(),
        1
    );
    assert_eq!(
        text.lines().filter(|line| line.starts_with("• ")).count(),
        3
    );
    assert!(text.contains("• line\\nbreak\\rx\\ty\\u0001\\u007f"));
    assert!(
        text.contains("?token=[redacted]"),
        "credentials are masked: {text}"
    );
    let raw = |text: &str| {
        text.chars().any(|ch| {
            (ch != '\n' && ch.is_control())
                || matches!(ch, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    };
    assert!(
        !raw(text),
        "no raw control, separator or bidi character reaches the dialog"
    );
    assert!(
        shown["detail"]
            .as_str()
            .unwrap()
            .starts_with("Workspace: file:///workspace\n")
    );

    window.answer(modal, Some("approve"));
    assert_eq!(settle(&creds, &posted.id)["status"], "approved");
    let racers: Vec<_> = (0..2)
        .map(|_| {
            let (creds, id) = (creds.clone(), posted.id.clone());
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
        ]
    );
    assert_eq!(consume(&creds, &posted.id), ("consumed".to_owned(), false));

    // Deny, Escape and an id that was not offered deny.
    for choice in [None, Some("deny"), Some("allow-site"), Some("Approve once")] {
        let (denied, reply) = window.decide(&creds, SERVER_A, &click(SITE), choice);
        assert_eq!(reply["status"], "denied", "{choice:?}");
        assert_eq!(consume(&creds, &denied.id), ("denied".to_owned(), false));
    }

    // The MCP server's own client against the same broker.
    let client = native_client::Broker::from_settings(
        Some(creds.url.clone()),
        Some(creds.token.clone()),
        Some(creds.epoch.clone()),
    )
    .expect("the published credentials are what the MCP server accepts");
    let mut ticket = native_client::Ticket::new("b".repeat(64));
    let created = client.create(&mut ticket, click(SITE)).expect("created");
    assert!(matches!(created.status, native_client::Status::Pending));
    let (modal, _) = window.modal();
    window.answer(modal, Some("approve"));
    let until = Instant::now() + WAIT;
    let decision = loop {
        let decision = client.status(&ticket).expect("status");
        if !matches!(decision.status, native_client::Status::Pending) {
            break decision;
        }
        assert!(Instant::now() < until);
        thread::sleep(Duration::from_millis(5));
    };
    assert!(matches!(decision.status, native_client::Status::Approved));
    assert!(client.consume(&ticket, decision).is_ok());
    assert!(
        client.consume(&ticket, decision).is_err(),
        "a replayed consume gets nothing"
    );
}

// Replaces "a ticket that expires while its approval dialog is open cannot be
// consumed".
#[test]
fn an_expired_ticket_withdraws_its_modal_and_cannot_be_consumed() {
    let mut window = Window::open();
    let creds = window.publish(EPOCH).unwrap();
    let id = new_id();
    let (code, _) = http(
        &creds,
        "POST",
        "/v1/requests",
        Some(&payload(&id, SERVER_A, EPOCH, &write(SITE), 2_000)),
    );
    assert_eq!(code, 201);
    let (modal, _) = window.modal();
    window.withdrawn(modal);
    // The person presses the button a moment too late.
    window.answer(modal, Some("allow-site"));
    window.sync();
    assert_eq!(get(&creds, &id)["status"], "expired");
    assert_eq!(consume(&creds, &id), ("expired".to_owned(), false));
    assert!(window.grants().is_empty());
    // The queue moves on.
    let (_, reply) = window.decide(&creds, SERVER_A, &click(SITE), Some("approve"));
    assert_eq!(reply["status"], "approved");
}

// --- revocation -------------------------------------------------------------

// Replaces "an approval from a dialog opened before a permission change
// cannot be consumed" and the revocation half of "real native VSIX broker
// activation waits for rotation, revokes old tickets, and closes on
// deactivation".
#[test]
fn a_settings_change_revokes_tickets_and_credentials() {
    let mut window = Window::open();
    let old = window.publish(EPOCH).unwrap();
    let (_here, _) = window.decide(&old, SERVER_A, &click(SITE), Some("approve"));
    let (there, _) = window.decide(&old, SERVER_A, &click(OTHER_SITE), Some("approve"));
    let open = post(&old, &click(OTHER_SITE));
    let (modal, _) = window.modal();

    // The origin is removed. The sidecar's `policy` revokes for this setting
    // (the broker's own narrowing is covered by its unit tests): what was
    // approved can no longer be consumed, the open modal is withdrawn and the
    // credentials end.
    window.set("browserOrigins", json!([OTHER_SITE]));
    window.withdrawn(modal);
    window.answer(modal, Some("approve"));
    assert!(refused(&old));
    assert!(!window.available());
    let new = window.publish(EPOCH_2).unwrap();
    assert_eq!(new.url, old.url);
    assert_ne!(new.token, old.token);
    assert!(refused(&old));
    for id in [&there.id, &open.id] {
        assert_eq!(consume(&new, id), ("invalidated".to_owned(), false));
    }
    let (fresh, reply) = window.decide(&new, SERVER_A, &click(OTHER_SITE), Some("approve"));
    assert_eq!(reply["status"], "approved");
    assert_eq!(consume(&new, &fresh.id), ("consumed".to_owned(), true));
    assert_eq!(consume(&new, &fresh.id), ("consumed".to_owned(), false));
}

// Replaces the approval half of "stop command and sidebar revoke definitions
// and explicit resume creates a fresh generation".
#[test]
fn an_emergency_stop_revokes_and_nothing_is_published_until_the_resume() {
    let mut window = Window::open();
    let old = window.publish(EPOCH).unwrap();
    let (granting, reply) = window.decide(&old, SERVER_A, &write(SITE), Some("allow-site"));
    assert_eq!(reply["granted"], "site_writes");
    let covered = post(&old, &write(SITE));
    assert_eq!(covered.status(), "approved");
    assert_eq!(window.grants().len(), 1);

    // `control` stops operations and revokes.
    window.approval(json!({"do": "stop", "stopped": true}));
    window.revoke("emergencyStop");
    assert!(refused(&old), "revoked credentials");
    assert!(window.grants().is_empty());
    assert!(
        window.publish(EPOCH_2).is_none(),
        "nothing is published while stopped"
    );
    assert!(!window.available());

    window.approval(json!({"do": "stop", "stopped": false}));
    window.revoke("emergencyStop");
    let new = window.publish(EPOCH_2).unwrap();
    assert_ne!(new.token, old.token);
    for id in [&granting.id, &covered.id] {
        assert_eq!(consume(&new, id), ("invalidated".to_owned(), false));
    }
    let asked = post(&new, &write(SITE));
    assert_eq!(
        asked.status(),
        "pending",
        "a grant never survives an emergency stop"
    );
    let (modal, _) = window.modal();
    window.answer(modal, None);
}

#[test]
fn folder_and_trust_changes_revoke() {
    let mut window = Window::open();
    let first = window.publish(EPOCH).unwrap();
    let (granting, _) = window.decide(&first, SERVER_A, &write(SITE), Some("allow-site"));
    assert_eq!(window.grants().len(), 1);

    window.set_folders(&["/workspace", "/second"]);
    assert!(
        refused(&first),
        "a workspace change revokes the credentials"
    );
    assert!(!window.available());
    assert!(window.grants().is_empty(), "and ends the grant");
    let second = window.publish(EPOCH_2).unwrap();
    assert_ne!(second.token, first.token);
    assert_eq!(
        consume(&second, &granting.id),
        ("invalidated".to_owned(), false)
    );
    let (approved, _) = window.decide(&second, SERVER_A, &click(SITE), Some("approve"));
    let (_, shown) = {
        let posted = post(&second, &click(SITE));
        let shown = window.modal();
        window.answer(shown.0, None);
        (posted, shown.1)
    };
    assert!(
        shown["detail"]
            .as_str()
            .unwrap()
            .starts_with("Workspace: file:///workspace\\nfile:///second\n"),
        "the dialog names the current workspace on one line: {shown}"
    );

    window.set_trusted(false);
    assert!(refused(&second), "a trust change revokes the credentials");
    assert!(
        window.publish(EPOCH).is_none(),
        "an untrusted workspace is offered nothing"
    );
    window.set_trusted(true);
    let third = window.publish(EPOCH).unwrap();
    assert!(![&first.token, &second.token].contains(&&third.token));
    assert_eq!(
        consume(&third, &approved.id),
        ("invalidated".to_owned(), false)
    );

    // No folder: nothing to approve for.
    window.set_folders(&[]);
    assert!(refused(&third));
    assert!(window.publish(EPOCH_2).is_none());
}

// --- standing grants --------------------------------------------------------

// Replaces "a site grant approves later eligible requests at POST time
// without a dialog, for the same server and destination origin only", "site
// grants evict the oldest scope at the cap and an explicit revoke affects
// only its own tickets" and "each auto-approval and grant change is logged
// to the output channel and published to the panel".
#[test]
fn grants_are_created_used_limited_and_revoked() {
    let origins: Vec<String> = (0..17)
        .map(|index| format!("https://scope-{index}.example"))
        .collect();
    let mut window = Window::with(|options| {
        options.shim.declare("browserOrigins", json!(origins));
    });
    let creds = window.publish(EPOCH).unwrap();

    // Created only by the site item of a dialog that offered it.
    let posted = post(&creds, &write(&origins[0]));
    let (modal, shown) = window.modal();
    let ids: Vec<_> = shown["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].clone())
        .collect();
    assert_eq!(ids, ["approve", "allow-site", "deny"]);
    assert!(shown["text"].as_str().unwrap().contains(
        "Grant: this server may send writes to https://scope-0.example without asking for 30 minutes."
    ));
    window.answer(modal, Some("allow-site"));
    let made = settle(&creds, &posted.id);
    assert_eq!(
        (made["status"].as_str(), made["granted"].as_str()),
        (Some("approved"), Some("site_writes"))
    );
    let (code, body) = http(&creds, "DELETE", &item(&posted.id), None);
    assert_eq!(
        (
            code,
            body["consumed_now"].as_bool(),
            body["granted"].as_str()
        ),
        (200, Some(true), Some("site_writes"))
    );

    // Used: approved inside the POST, without a dialog, counted and logged.
    let dialogs = window.modals();
    let covered = post(&creds, &write(&origins[0]));
    assert_eq!((covered.code, covered.status()), (201, "approved"));
    assert_eq!(covered.body["granted"], "site_writes");
    assert_eq!(window.modals(), dialogs, "no dialog");
    let listed = window.grants();
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (listed[0]["origin"].as_str(), listed[0]["uses"].as_u64()),
        (Some("https://scope-0.example"), Some(2))
    );
    assert_eq!(listed[0]["scope"], "site_writes");
    assert_eq!(
        listed[0]["expires_at"].as_u64().unwrap() - listed[0]["created_at"].as_u64().unwrap(),
        30 * 60_000
    );
    let logs = window.logs();
    assert!(logs.iter().any(|line| line == "site grant created: https://scope-0.example for server 11111111 (30 min; ends with the permission generation)"), "{logs:?}");
    assert!(logs.iter().any(|line| line
        == &format!(
            "approval {} approved by site grant https://scope-0.example (send_request, server 11111111, use 2, 30 min left)",
            covered.id
        )), "{logs:?}");
    // Not covered: another server, another origin, no grant field.
    for (server, summary) in [
        (SERVER_B, write(&origins[0])),
        (SERVER_A, write(&origins[1])),
        (SERVER_A, click(&origins[0])),
    ] {
        let (_, reply) = window.decide(&creds, server, &summary, None);
        assert_eq!(reply["status"], "denied");
    }

    // Limited: the seventeenth scope evicts the oldest.
    let mut tickets = vec![covered];
    for origin in &origins[1..] {
        let (posted, reply) = window.decide(&creds, SERVER_A, &write(origin), Some("allow-site"));
        assert_eq!(reply["granted"], "site_writes", "{origin}");
        tickets.push(posted);
    }
    let listed = window.grants();
    assert_eq!(
        listed
            .iter()
            .map(|grant| grant["origin"].as_str().unwrap())
            .collect::<Vec<_>>(),
        origins[1..].iter().map(String::as_str).collect::<Vec<_>>()
    );
    assert_eq!(
        post(&creds, &write(&origins[0])).status(),
        "pending",
        "the evicted scope asks again"
    );
    let (modal, _) = window.modal();
    window.answer(modal, None);

    // Revoked from the panel: the grant and what it approved, nothing else.
    let id = listed[0]["id"].as_str().unwrap();
    assert_eq!(
        window.approval(json!({"do": "revokeGrant", "id": id})),
        true
    );
    assert_eq!(
        window.approval(json!({"do": "revokeGrant", "id": id})),
        false,
        "already ended"
    );
    assert_eq!(
        window.approval(json!({"do": "revokeGrant", "id": "not-a-uuid"})),
        false
    );
    assert_eq!(window.grants().len(), 15);
    assert_eq!(
        consume(&creds, &tickets[1].id),
        ("invalidated".to_owned(), false)
    );
    for ticket in [&tickets[0], &tickets[2]] {
        assert_eq!(consume(&creds, &ticket.id), ("consumed".to_owned(), true));
    }
    assert!(
        window
            .logs()
            .iter()
            .any(|line| line.starts_with("site grant revoked (panel): https://scope-1.example"))
    );
    assert!(
        window.count("mcp.changed") == 0,
        "a grant never republishes the definition"
    );
}

// --- limits -----------------------------------------------------------------

// Acceptance: 16 servers, 16 pending, 8 per server.
#[test]
fn servers_and_pending_requests_are_limited() {
    let server = |index: usize| format!("{index:08x}-0000-4000-8000-000000000000");
    let mut window = Window::open();
    let creds = window.publish(EPOCH).unwrap();
    for _ in 0..8 {
        assert_eq!(post_as(&creds, SERVER_A, &click(SITE)).code, 201);
    }
    let ninth = post_as(&creds, SERVER_A, &click(SITE));
    assert_eq!(
        (ninth.code, &ninth.body),
        (429, &json!({"error": "limit"})),
        "eight per server"
    );
    for _ in 0..8 {
        assert_eq!(post_as(&creds, SERVER_B, &click(SITE)).code, 201);
    }
    let seventeenth = post_as(&creds, &server(3), &click(SITE));
    assert_eq!(
        (seventeenth.code, &seventeenth.body),
        (429, &json!({"error": "limit"})),
        "sixteen pending"
    );
    assert_eq!(window.modals(), 1, "one dialog at a time");

    let mut window = Window::open();
    let creds = window.publish(EPOCH).unwrap();
    for index in 0..16 {
        let (_, reply) = window.decide(&creds, &server(index), &click(SITE), Some("approve"));
        assert_eq!(reply["status"], "approved", "{index}");
    }
    let extra = post_as(&creds, &server(16), &click(SITE));
    assert_eq!(
        (extra.code, &extra.body),
        (429, &json!({"error": "server limit"}))
    );
    let known = post_as(&creds, &server(0), &click(SITE));
    assert_eq!(known.code, 201, "a known server is still served");
    let (modal, _) = window.modal();
    window.answer(modal, None);
}

// --- host conflict ----------------------------------------------------------

// Replaces "Ask broker is withheld when physical native control targets the
// VS Code host" and "Ask broker is withheld when a semantic-only native
// target is the VS Code host" (the broker's half).
#[test]
fn nothing_is_offered_while_the_target_can_operate_the_vs_code_host() {
    // `VsCodePeer` reports `/vscode/code` as the extension host's executable.
    let mut window = Window::with(|options| {
        options
            .shim
            .declare("desktopAppId", json!("host-app"))
            .declare("desktopAppPath", json!("/vscode/code"));
    });
    assert!(
        window.publish(EPOCH).is_none(),
        "the one-shot capability is withheld"
    );
    assert!(!window.available());

    // Another application is configured: the approval host is offered.
    window.set("desktopAppPath", json!("/Applications/fixture-app.app"));
    let creds = window.publish(EPOCH).expect("no conflict");
    let desktop = json!({
        "action": "click", "surface": "desktop", "target": "Notes window",
        "application": "host-app", "role": "button", "name": "Delete all",
        "risk": "consequential",
    });
    let (approved, reply) = window.decide(&creds, SERVER_A, &desktop, Some("approve"));
    assert_eq!(reply["status"], "approved");
    let open = post(&creds, &desktop);
    let (modal, shown) = window.modal();
    assert!(
        shown["text"]
            .as_str()
            .unwrap()
            .starts_with("Approve this desktop action once?")
    );

    // The target becomes the host itself: revoked with the change, and the
    // open dialog is withdrawn, so the target cannot press it.
    window.set("desktopAppPath", json!("/vscode/code"));
    window.withdrawn(modal);
    window.answer(modal, Some("approve"));
    assert!(refused(&creds));
    assert!(window.publish(EPOCH_2).is_none());
    window.set("desktopAppPath", json!("/Applications/fixture-app.app"));
    let again = window.publish(EPOCH_2).unwrap();
    for id in [&approved.id, &open.id] {
        assert_eq!(consume(&again, id), ("invalidated".to_owned(), false));
    }
}

// --- crossings on the real wire ---------------------------------------------

// Replaces "native VSIX never publishes credentials before the rotation
// acknowledgment". A revocation and a publication are sent back to back and
// run on different threads of the sidecar: whichever comes first, only
// credentials published after the revocation work.
#[test]
fn a_revocation_crossing_a_publication_never_leaves_a_stale_token_valid() {
    let mut window = Window::open();
    let mut last = window.publish(EPOCH).unwrap();
    let mut both_orders = [false, false];
    for round in 0..60 {
        let (first, second) = if round % 2 == 0 {
            ("revoke", "publish")
        } else {
            ("publish", "revoke")
        };
        let request = |action: &str| match action {
            "revoke" => json!({"op": "approval", "do": "revoke", "cause": "config"}),
            _ => json!({"op": "approval", "do": "publish", "epoch": EPOCH}),
        };
        let a = window.peer.request("$/probe", request(first));
        let b = window.peer.request("$/probe", request(second));
        let (a, b) = (
            window.peer.response(a).unwrap(),
            window.peer.response(b).unwrap(),
        );
        let published = if first == "publish" { a } else { b };
        let published = Creds {
            url: published["url"].as_str().unwrap().to_owned(),
            token: published["token"].as_str().unwrap().to_owned(),
            epoch: EPOCH.to_owned(),
        };
        if window.available() {
            // The publication came after the revocation.
            assert_ne!(published.token, last.token, "round {round}");
            assert!(!refused(&published), "round {round}");
            both_orders[0] = true;
        } else {
            // The revocation came last: what was published is dead.
            assert!(refused(&published), "round {round}");
            both_orders[1] = true;
        }
        assert!(refused(&last) || published == last, "round {round}");
        let next = window.publish(EPOCH).unwrap();
        if next != published {
            assert!(refused(&published), "round {round}");
        }
        last = next;
    }
    assert!(both_orders[0] || both_orders[1]);
}

// The answer of the modal and the revocation cross on the wire, in both
// orders, for both approving items. Whatever the sidecar makes of the answer,
// the ticket is never consumable and no grant exists afterwards.
#[test]
fn a_revocation_crossing_the_modal_answer_always_wins() {
    for answer_first in [true, false] {
        for choice in ["approve", "allow-site"] {
            let mut window = Window::open();
            let old = window.publish(EPOCH).unwrap();
            let posted = post(&old, &write(SITE));
            let (modal, _) = window.modal();
            if answer_first {
                // Both lines are in the pipe before the sidecar reads either.
                window.answer(modal, Some(choice));
                window.set_folders(&["/elsewhere"]);
            } else {
                window.set_folders(&["/elsewhere"]);
                window.withdrawn(modal);
                // The shim had already sent the answer when `$/cancel` arrived.
                window.answer(modal, Some(choice));
                window.sync();
            }
            assert!(refused(&old), "{answer_first} {choice}");
            assert!(window.grants().is_empty(), "{answer_first} {choice}");
            let new = window.publish(EPOCH_2).unwrap();
            assert_eq!(
                consume(&new, &posted.id),
                ("invalidated".to_owned(), false),
                "{answer_first} {choice}"
            );
            assert_eq!(
                post(&new, &write(SITE)).status(),
                "pending",
                "nothing covers it"
            );
            let (next, _) = window.modal();
            window.answer(next, None);
            // The late answer was not a protocol violation.
            window.sync();
        }
    }
}

// --- forging and replaying --------------------------------------------------

// Acceptance: another local process cannot forge or replay an approval
// (wrong token, wrong epoch, replayed ticket).
#[test]
fn another_local_process_cannot_forge_or_replay_an_approval() {
    let mut window = Window::open();
    let creds = window.publish(EPOCH).unwrap();
    let (approved, _) = window.decide(&creds, SERVER_A, &click(SITE), Some("approve"));
    let forbidden = (403, json!({"error": "forbidden"}));
    let route = item(&approved.id);
    let attempt = |token: &str, extra: &str| {
        http_raw(&creds.url, token, "DELETE", &route, None, extra).unwrap()
    };

    // Wrong token.
    let mut flipped = creds.token.clone().into_bytes();
    flipped[0] = if flipped[0] == b'A' { b'B' } else { b'A' };
    for token in [
        "A".repeat(43),
        creds.token[..42].to_owned(),
        format!("{}A", creds.token),
        String::from_utf8(flipped).unwrap(),
        String::new(),
    ] {
        assert_eq!(attempt(&token, ""), forbidden, "{} characters", token.len());
    }
    // A page in a local browser, with the token.
    assert_eq!(
        attempt(&creds.token, "Origin: https://example.com\r\n"),
        forbidden
    );
    // The token of another window.
    let mut other = Window::open();
    let foreign = other.publish(EPOCH).unwrap();
    assert_ne!(foreign.token, creds.token);
    assert_eq!(attempt(&foreign.token, ""), forbidden);
    assert_eq!(
        get(&creds, &approved.id)["status"],
        "approved",
        "none of that consumed it"
    );
    // There is nothing to call that approves.
    let pending = post(&creds, &click(SITE));
    let (modal, _) = window.modal();
    for (method, path) in [
        ("POST", format!("{}/approve", item(&pending.id))),
        ("PUT", item(&pending.id)),
        ("PATCH", item(&pending.id)),
        ("POST", "/v1/approvals".to_owned()),
    ] {
        let (code, _) = http_raw(
            &creds.url,
            &creds.token,
            method,
            &path,
            Some("{\"status\":\"approved\"}"),
            "",
        )
        .unwrap_or((405, Value::Null)); // a reset is a refusal too (Windows resets a connection closed before its body was read)
        assert!(matches!(code, 400 | 404 | 405), "{method} {path}: {code}");
    }
    let mut forged =
        serde_json::from_str::<Value>(&payload(&pending.id, SERVER_A, EPOCH, &click(SITE), 50_000))
            .unwrap();
    forged["status"] = json!("approved");
    assert_eq!(
        http(&creds, "POST", "/v1/requests", Some(&forged.to_string())).0,
        400
    );
    assert_eq!(get(&creds, &pending.id)["status"], "pending");
    window.answer(modal, None);
    assert_eq!(settle(&creds, &pending.id)["status"], "denied");

    // Wrong epoch, with the right token.
    let stale = payload(&new_id(), SERVER_A, EPOCH_2, &click(SITE), 50_000);
    assert_eq!(
        http(&creds, "POST", "/v1/requests", Some(&stale)),
        (409, json!({"error": "stale context"}))
    );

    // Replayed ticket.
    assert_eq!(consume(&creds, &approved.id), ("consumed".to_owned(), true));
    assert_eq!(
        consume(&creds, &approved.id),
        ("consumed".to_owned(), false)
    );
    let mut replay: Value = serde_json::from_str(&payload(
        &approved.id,
        SERVER_A,
        EPOCH,
        &click(SITE),
        50_000,
    ))
    .unwrap();
    replay["expires_at"] = approved.body["expires_at"].clone();
    let (code, body) = http(&creds, "POST", "/v1/requests", Some(&replay.to_string()));
    assert_eq!(
        (code, body["status"].as_str()),
        (200, Some("consumed")),
        "the tombstone answers"
    );
    replay["binding"] = json!("f".repeat(64));
    assert_eq!(
        http(&creds, "POST", "/v1/requests", Some(&replay.to_string())).0,
        409
    );
    assert_eq!(
        consume(&creds, &approved.id),
        ("consumed".to_owned(), false)
    );
    let dialogs = window.modals();
    assert_eq!(dialogs, 2, "no replay reached a dialog");

    // An old token after a revocation, and the old ticket with the new one.
    let (second, _) = window.decide(&creds, SERVER_A, &click(SITE), Some("approve"));
    window.revoke("config");
    assert_eq!(attempt(&creds.token, ""), forbidden);
    let new = window.publish(EPOCH).unwrap();
    assert_eq!(consume(&new, &second.id), ("invalidated".to_owned(), false));
}

// Design 2.2: a new sidecar has a new token; what an earlier one handed out
// is useless. Replaces the deactivation half of "real native VSIX broker
// activation waits for rotation, revokes old tickets, and closes on
// deactivation".
#[test]
fn every_sidecar_start_renews_the_credentials_and_the_end_closes_the_listener() {
    let mut first = Window::open();
    let old = first.publish(EPOCH).unwrap();
    let (approved, _) = first.decide(&old, SERVER_A, &click(SITE), Some("approve"));

    // The sidecar ends abnormally (its input closes without `shutdown`).
    first.peer.close_input();
    assert_eq!(first.peer.exit_code(WAIT), 0);
    assert!(
        gone(&old, &approved.id),
        "the listener is gone with the process"
    );

    // The shim starts a replacement for the same window.
    let mut second = Window::with(|options| options.restart = true);
    assert!(
        !second.available(),
        "nothing is served before the new publication"
    );
    let new = second.publish(EPOCH).unwrap();
    assert_ne!(
        new.token, old.token,
        "the same epoch does not bring the old token back"
    );
    let transplanted = Creds {
        url: new.url.clone(),
        ..old.clone()
    };
    assert!(refused(&transplanted), "the old token on the new listener");
    assert_eq!(
        http(&new, "GET", &item(&approved.id), None).0,
        404,
        "no ticket is carried over"
    );
    assert_eq!(http(&new, "DELETE", &item(&approved.id), None).0, 404);
    let stale = payload(&new_id(), SERVER_A, EPOCH_2, &click(SITE), 50_000);
    assert_eq!(
        http(&new, "POST", "/v1/requests", Some(&stale)).0,
        409,
        "the new token with another epoch"
    );

    // An orderly shutdown revokes and closes too.
    let (unconsumed, _) = second.decide(&new, SERVER_A, &click(SITE), Some("approve"));
    assert_eq!(second.peer.call("shutdown", json!({})), Ok(Value::Null));
    assert_eq!(second.peer.exit_code(WAIT), 0);
    assert!(gone(&new, &unconsumed.id));
}

// Design 2.3: the token passes the shim once, in the publication, and is
// never written to the log, the trace or standard error.
#[test]
fn the_token_is_not_logged_or_traced() {
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    let mut window = Window::with(|options| options.trace = Some(trace.clone()));
    let creds = window.publish(EPOCH).unwrap();
    let (_, reply) = window.decide(&creds, SERVER_A, &write(SITE), Some("allow-site"));
    assert_eq!(reply["granted"], "site_writes");
    assert_eq!(post(&creds, &write(SITE)).status(), "approved");
    window.revoke("config");
    let next = window.publish(EPOCH).unwrap();
    assert!(!window.logs().is_empty());
    let sent: Vec<_> = window
        .peer
        .shim
        .seen
        .iter()
        .map(|(_, params)| params.to_string())
        .collect();
    assert_eq!(window.peer.call("shutdown", json!({})), Ok(Value::Null));
    assert_eq!(window.peer.exit_code(WAIT), 0);
    let trace = std::fs::read_to_string(&trace).unwrap();
    assert!(trace.contains("ui.message") && trace.contains("$/probe"));
    let stderr = window.peer.stderr();
    for token in [&creds.token, &next.token] {
        assert!(!trace.contains(token.as_str()), "the trace holds a token");
        assert!(!stderr.contains(token.as_str()));
        assert!(
            sent.iter().all(|line| !line.contains(token.as_str())),
            "a log line or a dialog holds a token"
        );
    }
}

// --- the MCP server and the sidecar together --------------------------------

// The real MCP server (ask tier, scripted desktop helper) gets its approval
// from the sidecar's modal, and loses it with a revocation. Replaces, end to
// end, "a desktop approval summary for the configured application is shown as
// a native action with app data and can be approved once".
#[test]
fn the_mcp_server_acts_only_after_the_sidecars_modal_approves() {
    let dir = tempfile::tempdir().unwrap();
    let fake = Fake::new(dir.path()).script(json!({"elements": [
        {"id": "e_confirm", "role": "button", "name": "Confirm", "enabled": true},
        {"id": "e_remove", "role": "button", "name": "Remove", "enabled": true},
        {"id": "e_send", "role": "button", "name": "Send", "enabled": true},
        {"id": "e_publish", "role": "button", "name": "Publish", "enabled": true}]}));
    let helper_target = fake.script_path.to_string_lossy().into_owned();
    let mut window = Window::with(|options| {
        options
            .shim
            .declare("desktopAppId", json!("fixture"))
            .declare("desktopAppPath", json!(helper_target));
    });
    let creds = window.publish(EPOCH).expect("the approval host is offered");
    let config = fake.config(json!({"operationMode": "ask"}));
    let mut client = Client::launch_with(
        Some(&config),
        dir.path(),
        Some(&fake),
        &[
            ("ADL_APPROVAL_URL", creds.url.as_str()),
            ("ADL_APPROVAL_TOKEN", creds.token.as_str()),
            ("ADL_APPROVAL_EPOCH", creds.epoch.as_str()),
        ],
    );
    assert_eq!(
        client.call("adl_capabilities", json!({}))["operation_mode"],
        "ask"
    );
    let session = client.open_session();

    // A denied action is not asked again, so every round uses its own control.
    let prepare = |client: &mut Client, element: &str| {
        let observed = client.observe(&session);
        let prepared = client.call(
            "adl_prepare_desktop",
            json!({"session_id": session, "expected_revision": observed["revision"],
                "element_id": element, "action": {"operation": "click"}}),
        );
        assert_eq!(prepared["status"], "pending", "{prepared}");
        json!({"action": "commit", "session_id": session,
            "confirmation_id": prepared["confirmation_id"], "expected_revision": prepared["revision"]})
    };

    // Approved once.
    let commit = prepare(&mut client, "e_confirm");
    let (modal, shown) = window.modal();
    let text = shown["text"].as_str().unwrap();
    assert!(
        text.starts_with("Approve this desktop action once?"),
        "{text}"
    );
    assert!(text.contains("Application: fixture"));
    assert!(text.contains("Control (untrusted app data): Confirm (button)"));
    let early = client.call("adl_act", commit.clone());
    assert_eq!(early["status"], "pending", "{early}");
    assert_eq!(
        fake.count("act"),
        0,
        "nothing reaches the application before the person decides"
    );
    window.answer(modal, Some("approve"));
    let until = Instant::now() + WAIT;
    let sent = loop {
        let sent = client.call("adl_act", commit.clone());
        if sent["status"] != "pending" {
            break sent;
        }
        assert!(Instant::now() < until, "{sent}");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(sent["status"], "applied", "{sent}");
    assert_eq!(fake.count("act"), 1);
    assert_eq!(fake.ops("act").pop().unwrap()["approved"], true);
    let replay = client.call("adl_act", commit);
    assert_eq!(error_code(&replay), "E_STALE_STATE", "{replay}");
    assert_eq!(fake.count("act"), 1, "the confirmation is single-use");

    // Denied.
    let commit = prepare(&mut client, "e_remove");
    let (modal, _) = window.modal();
    window.answer(modal, None);
    window.sync();
    let denied = client.call("adl_act", commit);
    assert_ne!(denied["status"], "applied", "{denied}");
    assert_eq!(fake.count("act"), 1);

    // Approved, then revoked before the server consumes it.
    let commit = prepare(&mut client, "e_send");
    let (modal, _) = window.modal();
    window.answer(modal, Some("approve"));
    window.sync();
    window.set_folders(&["/elsewhere"]);
    let revoked = client.call("adl_act", commit);
    assert_ne!(revoked["status"], "applied", "{revoked}");
    assert_eq!(fake.count("act"), 1, "a revoked approval moves nothing");
    // The server holds dead credentials now: it cannot even ask.
    let observed = client.observe(&session);
    let blocked = client.call(
        "adl_prepare_desktop",
        json!({"session_id": session, "expected_revision": observed["revision"],
            "element_id": "e_publish", "action": {"operation": "click"}}),
    );
    assert_ne!(blocked["status"], "pending", "{blocked}");
    assert_eq!(
        window.modals(),
        3,
        "no dialog for a server with revoked credentials"
    );
    assert_eq!(fake.count("act"), 1);
}

// --- the panel follows the broker -------------------------------------------

/// The rows of standing grants in the renders the panel was sent so far, one
/// entry per render.
fn grant_renders(window: &Window) -> Vec<Vec<Value>> {
    window
        .peer
        .shim
        .seen
        .iter()
        .filter(|(method, params)| method == "panel.post" && params["message"]["type"] == "render")
        .filter_map(|(_, params)| {
            params["message"]["ops"]
                .as_array()?
                .iter()
                .filter(|op| op["id"] == "site-grants")
                .find_map(|op| op.get("rows").and_then(Value::as_array).cloned())
        })
        .collect()
}

/// Reads what the sidecar sends until `done` holds for the renders so far.
fn until_renders(window: &mut Window, what: &str, done: impl Fn(&[Vec<Value>]) -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done(&grant_renders(window)) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {:?}",
            grant_renders(window)
        );
        // Requests of the sidecar (none are expected here) stay unanswered.
        let _ = window.peer.next(Duration::from_millis(20));
    }
}

/// Waits until no render arrived for four periods of the shortened grant timer.
fn until_quiet(window: &mut Window, what: &str) {
    let deadline = Instant::now() + WAIT;
    let mut count = grant_renders(window).len();
    let mut since = Instant::now();
    while since.elapsed() < Duration::from_millis(600) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        let _ = window.peer.next(Duration::from_millis(20));
        let now = grant_renders(window).len();
        if now != count {
            count = now;
            since = Instant::now();
        }
    }
}

// The wiring `approval::on_grants_changed` -> `panel` and the grant timer, with
// the real broker, listener and panel in one sidecar: a grant the modal
// created appears in the open panel, its use and its remaining time are
// rendered again without anybody asking, and a revocation from the panel
// removes it. Replaces the host half of the `webview.test.cjs` grant list
// tests (the list itself is `panel_render::tests`).
#[test]
fn an_open_panel_follows_grants_as_they_are_created_used_tick_down_and_end() {
    let mut window = Window::with(|options| {
        options
            .env
            .push(("ADL_PANEL_GRANT_TICK_MS".to_owned(), "150".to_owned()));
    });
    let opened = window
        .peer
        .call(
            "panel.open",
            json!({"cspSource": "vscode-resource://media", "resources": {
                "css": "vscode-resource://media/settings.css",
                "js": "vscode-resource://media/settings.js",
                "brand": "vscode-resource://media/brand-mark.png",
            }}),
        )
        .expect("panel.open succeeds");
    assert!(opened["html"].as_str().unwrap().contains("site-grants"));
    window.peer.notify(
        "panel.message",
        json!({"message": {"type": "ready", "state": null}}),
    );
    until_renders(&mut window, "the first render", |renders| !renders.is_empty());
    assert!(grant_renders(&window).iter().all(Vec::is_empty));

    // No grant: once the start-up has settled, the timer (150 ms here)
    // renders nothing.
    until_quiet(&mut window, "the timer to stay quiet without a grant");

    // Created by the modal.
    let creds = window.publish(EPOCH).unwrap();
    let (_, reply) = window.decide(&creds, SERVER_A, &write(SITE), Some("allow-site"));
    assert_eq!(reply["granted"], "site_writes");
    until_renders(&mut window, "the new grant", |renders| {
        renders.last().is_some_and(|rows| rows.len() == 1)
    });
    let id = window.grants()[0]["id"].as_str().unwrap().to_owned();
    let row = grant_renders(&window).pop().unwrap().remove(0);
    assert!(row.to_string().contains(SITE), "{row}");

    // Used: the count in the row changes, with nothing else going on.
    let before = grant_renders(&window).pop().unwrap();
    let covered = post(&creds, &write(SITE));
    assert_eq!(covered.status(), "approved");
    until_renders(&mut window, "the use of the grant", |renders| {
        renders.last().is_some_and(|rows| rows.len() == 1 && *rows != before)
    });

    // The timer: renders keep arriving while the grant is listed.
    let ticking = grant_renders(&window).len();
    until_renders(&mut window, "two renders of the grant timer", |renders| {
        renders.len() >= ticking + 2
    });
    assert!(grant_renders(&window)[ticking..].iter().all(|rows| rows.len() == 1));

    // Revoked from the panel.
    window.peer.notify(
        "panel.message",
        json!({"message": {"type": "revokeSiteGrant", "id": id}}),
    );
    until_renders(&mut window, "the revoked grant to disappear", |renders| {
        renders.last().is_some_and(Vec::is_empty)
    });
    assert!(window.grants().is_empty());
    // And the timer is quiet again.
    until_quiet(&mut window, "the timer to stop after the last grant ended");

    // A revocation by the policy (not by the panel) is rendered too.
    let creds = window.publish(EPOCH).unwrap();
    let (_, reply) = window.decide(&creds, SERVER_A, &write(SITE), Some("allow-site"));
    assert_eq!(reply["granted"], "site_writes");
    until_renders(&mut window, "the second grant", |renders| {
        renders.last().is_some_and(|rows| rows.len() == 1)
    });
    window.revoke("config");
    until_renders(&mut window, "the grant to end with the revocation", |renders| {
        renders.last().is_some_and(Vec::is_empty)
    });
}
