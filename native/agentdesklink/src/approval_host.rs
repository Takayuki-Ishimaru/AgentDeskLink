//! Loopback HTTP endpoint of the approval broker.
//!
//! The MCP server (`crate::approval`) reaches the broker over
//! `http://127.0.0.1:<port>` with a bearer token. This module owns the socket
//! and the HTTP framing and nothing else: who may call and what a request
//! means is decided by the [`Owner`] that [`serve`] is given.
//!
//! The owner lives in the same process (the sidecar's
//! `extension_host::approval`). The listener keeps no credential of its own:
//! it asks the owner for every request, so rotating the token is one step
//! under the owner's lock and there is never a moment in which the listener
//! accepts a token the owner has already replaced.
//!
//! Child modules are named by path so that an integration test can include
//! this file with `#[path]`.

#[path = "approval_host/wire.rs"]
mod wire;

pub use wire::Request;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fmt, io,
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use uuid::Uuid;
use wire::{Reject, Response};

/// A connection must send its request and take its answer within this time.
const IO_BUDGET: Duration = Duration::from_secs(5);
const MAX_CONNECTIONS: usize = 32;
/// 32 bytes in base64url without padding.
pub const TOKEN_BYTES: usize = 43;

/// The bearer token of one credential generation.
///
/// Created from the operating system's random source and compared in constant
/// time. It has no `Display` and its `Debug` prints nothing of the value, so
/// it cannot reach a log by accident; [`Token::expose`] is the one way out.
#[derive(Clone)]
pub struct Token([u8; TOKEN_BYTES]);

impl Token {
    /// A fresh token. Three version-4 UUIDs (122 bits each from the system's
    /// random source) are condensed to 256 bits.
    pub fn generate() -> Self {
        let mut hash = Sha256::new();
        for _ in 0..3 {
            hash.update(Uuid::new_v4().as_bytes());
        }
        let text = URL_SAFE_NO_PAD.encode(hash.finalize());
        Self(
            text.as_bytes()
                .try_into()
                .expect("32 bytes are 43 base64url characters"),
        )
    }

    /// Constant-time comparison with what a caller presented.
    pub fn matches(&self, presented: &[u8]) -> bool {
        presented.len() == TOKEN_BYTES && bool::from(self.0.as_slice().ct_eq(presented))
    }

    /// The token text, for the launch environment of the MCP server only.
    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.0).expect("the token alphabet is ASCII")
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token(..)")
    }
}

/// The owner's answer to one request. The listener only passes on the
/// statuses of the approval protocol (200, 201, 400, 403, 404, 405, 408, 409,
/// 429) with a JSON object of at most 8 KiB; anything else becomes 503.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Value,
}

impl Reply {
    pub fn new(status: u16, body: Value) -> Self {
        Self { status, body }
    }
}

/// The broker behind the listener.
pub trait Owner: Send + Sync + 'static {
    /// The credential generation whose token equals `token`, compared in
    /// constant time. `None` refuses the request with 403 before anything
    /// else of it is looked at.
    fn authorize(&self, token: &[u8]) -> Option<u64>;

    /// Handles one authenticated, well-formed request. `generation` is what
    /// [`Owner::authorize`] returned for this connection; the owner must
    /// compare it with its current generation under the same lock that
    /// rotates the token, and answer 403 when it has moved on.
    fn handle(&self, generation: u64, request: Request) -> Reply;

    /// The listener can no longer accept connections. Nothing is served after
    /// this, so the owner should revoke what it has published.
    fn lost(&self) {}
}

/// What the accept loop needs; the in-process owner and the retired pipe
/// transport both provide it.
trait Backend: Send + Sync + 'static {
    fn authorize(&self, token: &[u8]) -> Option<u64>;
    fn request(&self, frame: wire::Frame, deadline: Instant) -> Result<Response, Reject>;
    /// Accepting failed for good.
    fn failed(&self);
}

struct Local(Arc<dyn Owner>);

impl Backend for Local {
    fn authorize(&self, token: &[u8]) -> Option<u64> {
        self.0.authorize(token)
    }

    fn request(&self, frame: wire::Frame, _deadline: Instant) -> Result<Response, Reject> {
        let reply = self.0.handle(frame.generation, frame.request);
        Response::from_owner(reply.status, reply.body)
    }

    fn failed(&self) {
        self.0.lost();
    }
}

struct Connection(Arc<AtomicUsize>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn accept(
    listener: TcpListener,
    authority: String,
    backend: Arc<dyn Backend>,
    closed: Arc<AtomicBool>,
) {
    let active = Arc::new(AtomicUsize::new(0));
    for accepted in listener.incoming() {
        if closed.load(Ordering::Acquire) {
            return;
        }
        let stream = match accepted {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                ) =>
            {
                continue;
            }
            Err(_) => {
                closed.store(true, Ordering::Release);
                backend.failed();
                return;
            }
        };
        if active.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            active.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let slot = Connection(Arc::clone(&active));
        let backend = Arc::clone(&backend);
        let authority = authority.clone();
        let deadline = Instant::now() + IO_BUDGET;
        let _ = thread::Builder::new()
            .name("adl-approval-http".into())
            .spawn(move || {
                let _slot = slot;
                connection(stream, &authority, &*backend, deadline);
            });
    }
}

fn connection(mut stream: TcpStream, authority: &str, backend: &dyn Backend, deadline: Instant) {
    let frame = wire::read(&mut stream, deadline, authority, |token| {
        backend.authorize(token)
    });
    match frame {
        Ok(frame) => {
            let head_request = frame.head_request;
            let response = backend.request(frame, deadline);
            wire::write(&mut stream, deadline, response, head_request);
        }
        Err(error) => wire::write(&mut stream, deadline, Err(error), false),
    }
}

fn bind() -> Result<(TcpListener, SocketAddr), &'static str> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|_| "cannot bind the local approval broker")?;
    let address = listener
        .local_addr()
        .map_err(|_| "cannot identify the local approval broker")?;
    Ok((listener, address))
}

/// A running endpoint. Dropping it closes the socket.
pub struct Listener {
    address: SocketAddr,
    closed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// `http://127.0.0.1:<port>`, the value of `ADL_APPROVAL_URL`.
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Stops accepting and releases the port. Requests already being handled
    /// finish within their five seconds; the owner decides what they get.
    pub fn close(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        if self.closed.swap(true, Ordering::AcqRel) {
            // The loop ended by itself (and may be the thread calling this).
            return;
        }
        // The accept loop only notices the flag when a connection arrives.
        if TcpStream::connect_timeout(&self.address, Duration::from_secs(1)).is_ok() {
            let _ = thread.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.close();
    }
}

/// Binds an ephemeral loopback port and serves `owner` on it from a
/// background thread. Returns as soon as the port is bound.
pub fn serve(owner: Arc<dyn Owner>) -> Result<Listener, &'static str> {
    let (listener, address) = bind()?;
    let closed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&closed);
    let thread = thread::Builder::new()
        .name("adl-approval-listener".into())
        .spawn(move || accept(listener, address.to_string(), Arc::new(Local(owner)), flag))
        .map_err(|_| "cannot start the local approval broker listener")?;
    Ok(Listener {
        address,
        closed,
        thread: Some(thread),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_token_has_the_wire_shape_and_is_never_printed() {
        let token = Token::generate();
        let text = token.expose().to_owned();
        assert_eq!(text.len(), TOKEN_BYTES);
        assert!(
            text.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
            "what the MCP server accepts as a token"
        );
        assert!(token.matches(text.as_bytes()));
        assert!(!token.matches(&text.as_bytes()[1..]));
        let mut other = text.clone().into_bytes();
        other[0] = if other[0] == b'A' { b'B' } else { b'A' };
        assert!(!token.matches(&other));
        assert_ne!(Token::generate().expose(), text, "tokens do not repeat");
        assert!(!format!("{token:?}").contains(&text));
    }
}
