//! The loopback HTTP endpoint of the approval broker (`src/approval_host.rs`)
//! served in this process, as the sidecar serves it, and called by the MCP
//! server's own client (`src/approval.rs`) and by raw sockets standing for
//! another local process.
//!
//! The owner here is a minimal one-shot broker: it shows what the endpoint
//! guarantees whatever the owner does (authentication before anything else,
//! framing, the five-second bound, rotation without a gap). The real broker
//! is tested in `src/extension_host/approval/tests.rs` and, on the real
//! binary, in `tests/extension_host_approval.rs`.

#[allow(dead_code, unused_imports)]
#[path = "../src/approval_host.rs"]
mod approval_host;
#[allow(dead_code)]
#[path = "../src/approval.rs"]
mod native_client;

use approval_host::{Listener, Owner, Reply, Request, Token};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const EPOCH: &str = "99999999-9999-4999-8999-999999999999";
const TICKET: &str = "abcdef01-0000-4000-8000-000000000001";
const WAIT: Duration = Duration::from_secs(7);

#[derive(Default)]
struct Book {
    generation: u64,
    /// Every request the endpoint handed over, with the generation it was
    /// authorised for.
    seen: Vec<(u64, Request)>,
    tickets: HashMap<String, (Value, &'static str)>,
    /// When set, every request gets this instead.
    canned: Option<Reply>,
}

/// One token, tickets that are approved as soon as they are polled, and a
/// consume that succeeds once.
struct OneShot {
    token: Mutex<Token>,
    book: Mutex<Book>,
}

impl OneShot {
    fn rotate(&self) -> String {
        // One lock order everywhere: book, then token.
        let mut book = self.book.lock().unwrap();
        let mut token = self.token.lock().unwrap();
        *token = Token::generate();
        book.generation += 1;
        token.expose().to_owned()
    }

    fn seen(&self) -> usize {
        self.book.lock().unwrap().seen.len()
    }
}

impl Owner for OneShot {
    fn authorize(&self, token: &[u8]) -> Option<u64> {
        let book = self.book.lock().unwrap();
        self.token
            .lock()
            .unwrap()
            .matches(token)
            .then_some(book.generation)
    }

    fn handle(&self, generation: u64, request: Request) -> Reply {
        let mut book = self.book.lock().unwrap();
        book.seen.push((
            generation,
            match &request {
                Request::Create { payload } => Request::Create {
                    payload: payload.clone(),
                },
                Request::Status { id } => Request::Status { id: id.clone() },
                Request::Consume { id } => Request::Consume { id: id.clone() },
                Request::Unsupported { id } => Request::Unsupported { id: id.clone() },
            },
        ));
        if generation != book.generation {
            return Reply::new(403, json!({"error": "forbidden"}));
        }
        if let Some(canned) = &book.canned {
            return canned.clone();
        }
        let view = |entry: &Value, status: &str| {
            json!({
                "v": 1, "request_id": entry["request_id"], "binding": entry["binding"],
                "expires_at": entry["expires_at"], "status": status,
            })
        };
        match request {
            Request::Create { payload } => {
                let Ok(entry) = serde_json::from_str::<Value>(&payload) else {
                    return Reply::new(400, json!({"error": "invalid request"}));
                };
                let id = entry["request_id"].as_str().unwrap_or_default().to_owned();
                let body = view(&entry, "pending");
                book.tickets.insert(id, (entry, "pending"));
                Reply::new(201, body)
            }
            Request::Status { id } => match book.tickets.get_mut(&id) {
                Some((entry, status)) => {
                    if *status == "pending" {
                        *status = "approved";
                    }
                    Reply::new(200, view(entry, status))
                }
                None => Reply::new(404, json!({"error": "not found"})),
            },
            Request::Consume { id } => match book.tickets.get_mut(&id) {
                Some((entry, status)) => {
                    let now = *status == "approved";
                    if now {
                        *status = "consumed";
                    }
                    let mut body = view(entry, status);
                    body["consumed_now"] = json!(now);
                    Reply::new(200, body)
                }
                None => Reply::new(404, json!({"error": "not found"})),
            },
            Request::Unsupported { .. } => Reply::new(405, json!({"error": "method not allowed"})),
        }
    }
}

struct Host {
    owner: Arc<OneShot>,
    listener: Listener,
    token: String,
}

impl Host {
    fn start() -> Self {
        let token = Token::generate();
        let text = token.expose().to_owned();
        let owner = Arc::new(OneShot {
            token: Mutex::new(token),
            book: Mutex::new(Book {
                generation: 4,
                ..Book::default()
            }),
        });
        let listener = approval_host::serve(owner.clone()).expect("the endpoint starts");
        Self {
            owner,
            listener,
            token: text,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.listener
            .url()
            .strip_prefix("http://")
            .expect("a loopback URL")
            .parse()
            .expect("an address")
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect_timeout(&self.addr(), Duration::from_secs(2)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream.set_write_timeout(Some(WAIT)).unwrap();
        stream
    }

    fn issue(&self, method: &str, route: &str, token: &str, extra_headers: &str) -> TcpStream {
        let mut stream = self.connect();
        write!(
            stream,
            "{method} {route} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\n{extra_headers}\r\n",
            self.addr()
        )
        .unwrap();
        stream
    }
}

fn answer(mut stream: TcpStream) -> (u16, String, String) {
    let mut bytes = String::new();
    stream.read_to_string(&mut bytes).unwrap();
    let (headers, body) = bytes.split_once("\r\n\r\n").unwrap();
    let code = headers.split(' ').nth(1).unwrap().parse().unwrap();
    (code, headers.to_owned(), body.to_owned())
}

fn assert_http(stream: TcpStream, code: u16, expected: Value) {
    let (status, headers, body) = answer(stream);
    assert_eq!(status, code, "{headers}");
    assert!(headers.contains("Cache-Control: no-store"));
    assert!(headers.contains("X-Content-Type-Options: nosniff"));
    assert!(headers.contains("Connection: close"));
    assert!(headers.contains(&format!("Content-Length: {}\r\n", body.len())));
    assert!(
        !headers.to_ascii_lowercase().contains("access-control"),
        "no CORS"
    );
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
}

fn forbidden() -> Value {
    json!({"error": "forbidden"})
}

#[test]
fn the_mcp_servers_client_creates_polls_and_consumes_through_the_listener() {
    let host = Host::start();
    assert!(host.listener.url().starts_with("http://127.0.0.1:"));
    let client = native_client::Broker::from_settings(
        Some(host.listener.url()),
        Some(host.token.clone()),
        Some(EPOCH.to_owned()),
    )
    .expect("the endpoint's URL and a generated token are what the client accepts");
    let mut ticket = native_client::Ticket::new("b".repeat(64));
    client
        .create(
            &mut ticket,
            json!({"action": "fixture", "surface": "browser", "origin": "https://example.test"}),
        )
        .unwrap();
    let decision = client.status(&ticket).unwrap();
    assert!(matches!(decision.status, native_client::Status::Approved));
    assert!(client.consume(&ticket, decision).is_ok());
    assert!(client.consume(&ticket, decision).is_err(), "consumed once");

    let book = host.owner.book.lock().unwrap();
    assert_eq!(book.seen.len(), 4);
    assert!(book.seen.iter().all(|(generation, _)| *generation == 4));
    let Request::Create { payload } = &book.seen[0].1 else {
        panic!("the first request creates");
    };
    let submitted: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(submitted["control_epoch"], EPOCH);
    let id = submitted["request_id"].as_str().unwrap();
    assert_eq!(book.seen[1].1, Request::Status { id: id.to_owned() });
    assert_eq!(book.seen[2].1, Request::Consume { id: id.to_owned() });
}

#[test]
fn authority_and_framing_are_checked_before_the_owner_sees_anything() {
    let host = Host::start();
    let route = format!("/v1/requests/{TICKET}");
    let other = Token::generate();
    for (token, headers) in [
        (other.expose(), ""),
        (&host.token[..42], ""),
        ("", ""),
        (host.token.as_str(), "Origin: https://example.test\r\n"),
    ] {
        assert_http(host.issue("GET", &route, token, headers), 403, forbidden());
    }
    // A token is not a query parameter, a cookie or another scheme.
    for request in [
        format!(
            "GET {route}?token={} HTTP/1.1\r\nHost: {}\r\n\r\n",
            host.token,
            host.addr()
        ),
        format!(
            "GET {route} HTTP/1.1\r\nHost: {}\r\nCookie: token={}\r\n\r\n",
            host.addr(),
            host.token
        ),
        format!(
            "GET {route} HTTP/1.1\r\nHost: {}\r\nAuthorization: Basic {}\r\n\r\n",
            host.addr(),
            host.token
        ),
        format!(
            "GET {route} HTTP/1.1\r\nHost: {0}\r\nAuthorization: Bearer {1}\r\nAuthorization: Bearer {1}\r\n\r\n",
            host.addr(),
            host.token
        ),
    ] {
        let mut stream = host.connect();
        stream.write_all(request.as_bytes()).unwrap();
        let (code, ..) = answer(stream);
        assert!(matches!(code, 400 | 403), "{code} for {request}");
    }
    // Another name for the same socket (DNS rebinding) is not the authority.
    let mut wrong_host = host.connect();
    write!(
        wrong_host,
        "GET {route} HTTP/1.1\r\nHost: localhost:{}\r\nAuthorization: Bearer {}\r\n\r\n",
        host.addr().port(),
        host.token
    )
    .unwrap();
    assert_http(wrong_host, 403, forbidden());
    for extra in [
        "Content-Type: application/json\r\nContent-Length: 2\r\nContent-Length: 2\r\n",
        "Content-Type: application/json\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n",
        "Content-Type: application/json\r\nContent-Length: 65537\r\n",
        "Content-Type: application/json; charset=utf-8\r\nContent-Length: 2\r\n",
    ] {
        assert_http(
            host.issue("POST", "/v1/requests", &host.token, extra),
            400,
            json!({"error": "invalid request"}),
        );
    }
    assert_http(
        host.issue("GET", "/v1/approve", &host.token, ""),
        404,
        json!({"error": "not found"}),
    );
    assert_http(
        host.issue(
            "POST",
            &format!("/v1/requests/{TICKET}/approve"),
            &host.token,
            "",
        ),
        404,
        json!({"error": "not found"}),
    );
    assert_eq!(host.owner.seen(), 0, "nothing above reached the owner");

    // A valid request reaches it exactly as sent, even when the body arrives in pieces.
    let payload = "{\"fixture\":\"例\"}";
    let mut create = host.issue(
        "POST",
        "/v1/requests",
        &host.token,
        &format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ),
    );
    create.write_all(&payload.as_bytes()[..1]).unwrap();
    create.write_all(&payload.as_bytes()[1..]).unwrap();
    let (code, ..) = answer(create);
    assert_eq!(code, 201);
    assert_eq!(
        host.owner.book.lock().unwrap().seen[0],
        (
            4,
            Request::Create {
                payload: payload.to_owned()
            }
        )
    );
    // An unexpected method on a ticket is the owner's to refuse.
    let (code, headers, _) = answer(host.issue("PATCH", &route, &host.token, ""));
    assert_eq!(code, 405);
    assert!(headers.contains("Allow: GET, POST, DELETE"));
}

#[test]
fn a_rotation_refuses_the_old_token_at_once_and_requests_already_authorised() {
    let host = Host::start();
    let route = format!("/v1/requests/{TICKET}");
    // Authorised under generation 4, but its body has not arrived yet.
    let payload = json!({"request_id": TICKET, "binding": "b", "expires_at": 1}).to_string();
    let mut in_flight = host.issue(
        "POST",
        "/v1/requests",
        &host.token,
        &format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ),
    );
    // Let the endpoint read the head before the token changes.
    thread::sleep(Duration::from_millis(200));
    let new = host.owner.rotate();
    in_flight.write_all(payload.as_bytes()).unwrap();
    assert_http(in_flight, 403, forbidden());
    {
        let book = host.owner.book.lock().unwrap();
        assert_eq!(book.seen.len(), 1);
        assert_eq!(
            book.seen[0].0, 4,
            "the owner is told which generation was authorised"
        );
        assert!(book.tickets.is_empty(), "the stale request created nothing");
    }
    assert_http(host.issue("GET", &route, &host.token, ""), 403, forbidden());
    assert_eq!(
        host.owner.seen(),
        1,
        "the old token no longer reaches the owner"
    );
    assert_http(
        host.issue("GET", &route, &new, ""),
        404,
        json!({"error": "not found"}),
    );
    assert_eq!(host.owner.book.lock().unwrap().seen[1].0, 5);
}

#[test]
fn an_owner_reply_outside_the_protocol_becomes_unavailable() {
    let host = Host::start();
    let route = format!("/v1/requests/{TICKET}");
    for canned in [
        Reply::new(500, json!({"error": "boom"})),
        Reply::new(302, json!({"location": "https://example.test"})),
        Reply::new(200, json!("approved")),
        Reply::new(200, json!({"padding": "x".repeat(9000)})),
    ] {
        host.owner.book.lock().unwrap().canned = Some(canned);
        assert_http(
            host.issue("GET", &route, &host.token, ""),
            503,
            json!({"error": "approval broker unavailable"}),
        );
    }
    // A HEAD request is answered without a body.
    host.owner.book.lock().unwrap().canned = None;
    let (code, headers, body) = answer(host.issue("HEAD", &route, &host.token, ""));
    assert_eq!((code, body.as_str()), (405, ""), "{headers}");
}

#[test]
fn an_unfinished_request_ends_within_five_seconds_and_closing_releases_the_port() {
    let mut host = Host::start();
    let mut partial = host.issue(
        "POST",
        "/v1/requests",
        &host.token,
        "Content-Type: application/json\r\nContent-Length: 64\r\n",
    );
    partial.write_all(b"{").unwrap();
    let started = Instant::now();
    let mut dribbling = partial.try_clone().unwrap();
    let writes = thread::spawn(move || {
        while started.elapsed() < WAIT {
            thread::sleep(Duration::from_millis(200));
            if dribbling.write_all(b" ").is_err() {
                break;
            }
        }
    });
    let mut closed = Vec::new();
    match partial.read_to_end(&mut closed) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        Err(error) => panic!("{error}"),
    }
    assert!(
        started.elapsed() < WAIT,
        "the five-second request bound was exceeded"
    );
    writes.join().unwrap();
    assert_eq!(host.owner.seen(), 0, "a partial body reached the owner");

    // After closing, nothing reaches the owner. The port is normally closed;
    // if another test's listener got the same number meanwhile, it refuses.
    let address = host.addr();
    host.listener.close();
    host.listener.close();
    if let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(500)) {
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(
            stream,
            "GET /v1/requests/{TICKET} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\n\r\n",
            host.token
        )
        .unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply);
        assert!(
            reply.is_empty() || reply.starts_with("HTTP/1.1 403 "),
            "{reply}"
        );
    }
    assert_eq!(host.owner.seen(), 0);
}
