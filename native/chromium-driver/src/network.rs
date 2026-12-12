use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;
use url::{Host, Position, Url};

use crate::http::{self, Response, ResponseMode};
use crate::warnings;
use crate::{BrowserOptions, DriverError as Error, Result, check, scope::Scope};

mod proxy;
pub use proxy::BrowserProxy;

const POLL: Duration = Duration::from_millis(100);
const MAX_CONNECT: Duration = Duration::from_secs(2);
pub(crate) const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

pub(crate) enum Method<'data> {
    Get,
    Head,
    Options,
    /// One guarded application write: an exact verb from `WRITE_VERBS` with the
    /// original body bytes and, when the body needs one, its media type.
    Write {
        verb: &'static str,
        body: &'data [u8],
        content_type: Option<&'data str>,
    },
}

const WRITE_VERBS: [&str; 4] = ["POST", "PUT", "PATCH", "DELETE"];
const MAX_FORM_BODY: usize = 16 * 1024;
const MAX_JSON_BODY: usize = 64 * 1024;
const MAX_TEXT_BODY: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteMedia {
    Json,
    Form,
    Text,
}

pub(crate) fn write_verb(verb: &str) -> Option<&'static str> {
    WRITE_VERBS.into_iter().find(|known| *known == verb)
}

fn write_media(content_type: &str) -> Option<WriteMedia> {
    if content_type.len() > 128
        || !content_type.is_ascii()
        || content_type.chars().any(char::is_control)
    {
        return None;
    }
    let (media, parameters) = content_type
        .split_once(';')
        .map_or((content_type, None), |(media, rest)| (media, Some(rest)));
    if let Some(parameters) = parameters {
        let (key, value) = parameters.split_once('=')?;
        let value = value.trim();
        let charset = value.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).unwrap_or(value);
        if !key.trim().eq_ignore_ascii_case("charset") || !charset.eq_ignore_ascii_case("utf-8") {
            return None;
        }
    }
    let media = media.trim();
    if media.eq_ignore_ascii_case("application/json") {
        Some(WriteMedia::Json)
    } else if media.eq_ignore_ascii_case(FORM_CONTENT_TYPE) {
        Some(WriteMedia::Form)
    } else if media.eq_ignore_ascii_case("text/plain") {
        Some(WriteMedia::Text)
    } else {
        None
    }
}

/// Fail-closed checks for an application write, run before any socket exists.
pub(crate) fn validate_write(
    verb: &str,
    body: &[u8],
    content_type: Option<&str>,
) -> Result<Option<WriteMedia>> {
    if write_verb(verb).is_none() {
        return Err(Error::Unsupported);
    }
    let media = content_type
        .map(|content_type| write_media(content_type).ok_or(Error::Unsupported))
        .transpose()?;
    match media {
        Some(WriteMedia::Json) => {
            if body.len() > MAX_JSON_BODY {
                return Err(Error::Limit);
            }
            if serde_json::from_slice::<Value>(body).is_err() {
                return Err(Error::InvalidInput);
            }
        }
        Some(WriteMedia::Form) => {
            if body.len() > MAX_FORM_BODY {
                return Err(Error::Limit);
            }
            if std::str::from_utf8(body).is_err() {
                return Err(Error::InvalidInput);
            }
        }
        Some(WriteMedia::Text) => {
            if body.len() > MAX_TEXT_BODY {
                return Err(Error::Limit);
            }
            if std::str::from_utf8(body).is_err() {
                return Err(Error::InvalidInput);
            }
        }
        None => {
            if !body.is_empty() {
                return Err(Error::InvalidInput);
            }
        }
    }
    Ok(media)
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

fn tls_config() -> Result<Arc<ClientConfig>> {
    static TLS: OnceLock<Result<Arc<ClientConfig>>> = OnceLock::new();
    TLS.get_or_init(|| {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| Error::Transport)?
                .with_root_certificates(roots)
                .with_no_client_auth();
        Ok(Arc::new(config))
    })
    .clone()
}

fn connect(
    scope: &Scope,
    url: &Url,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<(Box<dyn Stream>, Option<SocketAddr>)> {
    let addresses = scope.resolve(url, until, cancel)?;
    if let Some(proxy) = &scope.proxy {
        let destination = *addresses.first().ok_or(Error::Denied)?;
        let endpoint = proxy.endpoint();
        let socket: Box<dyn Stream> = Box::new(
            dial(
                crate::scope::resolve_endpoint(endpoint, until, cancel)?,
                until,
                cancel,
            )
            .inspect_err(|error| {
                if *error == Error::Transport {
                    warnings::note_cause(warnings::PROXY_UNREACHABLE);
                }
            })?,
        );
        let mut relay = if endpoint.scheme() == "https" {
            connect_tls(socket, endpoint, until, cancel)?
        } else {
            socket
        };
        if url.scheme() == "http" {
            return Ok((relay, Some(destination)));
        }
        proxy
            .tunnel(&mut relay, url, destination, until, cancel)
            .inspect_err(|error| match error {
                Error::Denied => warnings::note_cause(warnings::PROXY_CONNECT_REFUSED),
                Error::Transport => warnings::note_cause(warnings::PROXY_UNREACHABLE),
                _ => {}
            })?;
        return Ok((connect_tls(relay, url, until, cancel)?, None));
    }

    let socket: Box<dyn Stream> = Box::new(dial(addresses, until, cancel).inspect_err(|error| {
        if *error == Error::Transport {
            warnings::note_cause(warnings::TRANSPORT_FAILURE);
        }
    })?);
    if url.scheme() == "http" {
        return Ok((socket, None));
    }
    Ok((connect_tls(socket, url, until, cancel)?, None))
}

fn dial(addresses: Vec<SocketAddr>, until: Instant, cancel: &AtomicBool) -> Result<TcpStream> {
    for address in addresses {
        check(until, cancel)?;
        let time = until
            .saturating_duration_since(Instant::now())
            .min(MAX_CONNECT);
        if let Ok(stream) = TcpStream::connect_timeout(&address, time) {
            check(until, cancel)?;
            stream
                .set_read_timeout(Some(POLL))
                .map_err(|_| Error::Transport)?;
            stream
                .set_write_timeout(Some(POLL))
                .map_err(|_| Error::Transport)?;
            return Ok(stream);
        }
    }
    check(until, cancel)?;
    Err(Error::Transport)
}

fn connect_tls(
    mut socket: Box<dyn Stream>,
    url: &Url,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Box<dyn Stream>> {
    let name = match url.host() {
        Some(Host::Domain(host)) => host.to_owned(),
        Some(Host::Ipv4(address)) => address.to_string(),
        Some(Host::Ipv6(address)) => address.to_string(),
        None => return Err(Error::Denied),
    };
    let name = ServerName::try_from(name).map_err(|_| Error::Denied)?;
    let mut connection =
        ClientConnection::new(tls_config()?, name).map_err(|_| Error::Transport)?;
    while connection.is_handshaking() {
        check(until, cancel)?;
        match connection.complete_io(&mut socket) {
            Ok((0, 0)) if connection.is_handshaking() => {
                warnings::note_cause(warnings::TRANSPORT_FAILURE);
                return Err(Error::Transport);
            }
            Ok(_) => {}
            Err(error) if temporary(&error) => {}
            // Site certificate errors are terminal. There is no HTTP fallback.
            Err(error) => {
                // rustls reports protocol, certificate and alert failures as invalid data; a socket
                // that was reset or closed is a transport failure.
                warnings::note_cause(if error.kind() == io::ErrorKind::InvalidData {
                    warnings::TLS_HANDSHAKE_FAILED
                } else {
                    warnings::TRANSPORT_FAILURE
                });
                return Err(Error::Transport);
            }
        }
    }
    Ok(Box::new(StreamOwned::new(connection, socket)))
}

pub(crate) fn fetch(
    scope: &Scope,
    url: &Url,
    method: Method<'_>,
    headers: Option<&Value>,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Response> {
    fetch_with_guard(scope, url, method, headers, until, cancel, || Ok(()))
}

pub struct StreamedResponse {
    pub status: u16,
    pub location: Option<String>,
}

/// Stream one HTTPS GET without implicit redirects, credentials or partial bodies.
pub fn stream_https_get(
    url: &Url,
    output: &mut impl Write,
    max_body: usize,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<StreamedResponse> {
    if url.scheme() != "https" {
        return Err(Error::Denied);
    }
    let scope = Scope::new(&BrowserOptions {
        allowed_origins: vec![url.origin().ascii_serialization()],
        resource_origins: Vec::new(),
        allow_loopback: false,
        javascript: false,
    })?;
    let url = scope.route(url.as_str(), true)?;
    let origin = url.origin().ascii_serialization();
    let host = origin.strip_prefix("https://").ok_or(Error::Denied)?;
    let path = &url[Position::BeforePath..];
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept: */*\r\nAccept-Encoding: identity\r\nUser-Agent: AgentDeskLink\r\n\r\n"
    );
    let (mut connection, _) = connect(&scope, &url, until, cancel)?;
    send(
        &mut connection,
        request.as_bytes(),
        until,
        cancel,
        || Ok(()),
        &mut false,
    )?;
    let response =
        http::read_update_response(BufReader::new(connection), output, max_body, until, cancel)?;
    let mut locations = response
        .headers
        .into_iter()
        .filter(|(key, _)| key == "location");
    let location = locations.next().map(|(_, value)| value);
    if locations.next().is_some() {
        return Err(Error::Transport);
    }
    Ok(StreamedResponse {
        status: response.status,
        location,
    })
}

pub(crate) fn fetch_with_guard(
    scope: &Scope,
    url: &Url,
    method: Method<'_>,
    headers: Option<&Value>,
    until: Instant,
    cancel: &AtomicBool,
    before_send: impl FnOnce() -> Result<()>,
) -> Result<Response> {
    fetch_inner(scope, url, method, headers, None, None, until, cancel, before_send)
}

/// Forward Chromium's cookie header only for the one origin bound to a visible
/// handoff session. The caller verifies the DevTools session and top frame.
pub(crate) fn fetch_in_browser_session(
    scope: &Scope,
    url: &Url,
    method: Method<'_>,
    headers: Option<&Value>,
    bound: &url::Origin,
    response_limit: Option<usize>,
    until: Instant,
    cancel: &AtomicBool,
    before_send: impl FnOnce() -> Result<()>,
) -> Result<Response> {
    if &url.origin() != bound {
        return Err(Error::Denied);
    }
    let browser = BrowserRequest {
        cookie: chromium_cookie(headers)?,
        preserve_document_origin: false,
    };
    fetch_inner(scope, url, method, headers, Some(browser), response_limit, until, cancel, before_send)
}

pub(crate) fn fetch_manual_document(
    scope: &Scope,
    url: &Url,
    method: Method<'_>,
    headers: &Value,
    bound: &url::Origin,
    response_limit: usize,
    until: Instant,
    cancel: &AtomicBool,
    before_send: impl FnOnce() -> Result<()>,
) -> Result<Response> {
    if &url.origin() != bound {
        return Err(Error::Denied);
    }
    let browser = BrowserRequest {
        cookie: chromium_cookie(Some(headers))?,
        preserve_document_origin: true,
    };
    fetch_inner(scope, url, method, Some(headers), Some(browser), Some(response_limit), until, cancel, before_send)
}

struct BrowserRequest<'a> {
    cookie: Option<&'a str>,
    preserve_document_origin: bool,
}

fn chromium_cookie(headers: Option<&Value>) -> Result<Option<&str>> {
    let Some(headers) = headers.and_then(Value::as_object) else {
        return Ok(None);
    };
    let mut values = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("cookie"));
    let Some((_, value)) = values.next() else {
        return Ok(None);
    };
    let value = value.as_str().ok_or(Error::Denied)?;
    if values.next().is_some()
        || value.len() > 8192
        || !value.bytes().all(|byte| (32..=126).contains(&byte))
    {
        return Err(Error::Denied);
    }
    Ok(Some(value))
}

fn fetch_inner(
    scope: &Scope,
    url: &Url,
    method: Method<'_>,
    headers: Option<&Value>,
    browser: Option<BrowserRequest<'_>>,
    response_limit: Option<usize>,
    until: Instant,
    cancel: &AtomicBool,
    before_send: impl FnOnce() -> Result<()>,
) -> Result<Response> {
    check(until, cancel)?;
    let origin = url.origin().ascii_serialization();
    let host = origin.split_once("://").ok_or(Error::Denied)?.1;
    let write = match method {
        Method::Write { verb, body, content_type } => {
            validate_write(verb, body, content_type)?;
            Some((body, content_type))
        }
        _ => None,
    };
    let preserve_document_origin = browser
        .as_ref()
        .is_some_and(|request| request.preserve_document_origin);
    let mut write_origin = None;
    let mut forwarded = String::new();
    if let Some(headers) = headers.and_then(Value::as_object) {
        for (name, value) in headers {
            if !["accept", "accept-language", "origin", "user-agent"]
                .iter()
                .any(|key| name.eq_ignore_ascii_case(key))
            {
                continue;
            }
            let value = value.as_str().ok_or(Error::Denied)?;
            if value.len() > 2048 || value.chars().any(char::is_control) {
                return Err(Error::Denied);
            }
            if write.is_some() && name.eq_ignore_ascii_case("origin") {
                if write_origin.is_some() || (value != origin && !(preserve_document_origin && value == "null")) {
                    return Err(Error::Denied);
                }
                write_origin = Some(value);
                continue;
            }
            forwarded.push_str(name);
            forwarded.push_str(": ");
            forwarded.push_str(value);
            forwarded.push_str("\r\n");
        }
    }
    let (mut connection, forward_to) = connect(scope, url, until, cancel)?;
    let forward_path = scope
        .proxy
        .as_ref()
        .zip(forward_to)
        .map(|(proxy, destination)| proxy.absolute_http_path(url, destination))
        .transpose()?;
    let path = forward_path
        .as_deref()
        .unwrap_or(&url[Position::BeforePath..Position::AfterQuery]);
    let verb = match method {
        Method::Get => "GET",
        Method::Head => "HEAD",
        Method::Options => "OPTIONS",
        Method::Write { verb, .. } => verb,
    };
    let mut request = format!(
        "{verb} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept-Encoding: identity\r\n"
    );
    request.push_str(&forwarded);
    if let Some(cookie) = browser.and_then(|request| request.cookie) {
        request.push_str("Cookie: ");
        request.push_str(cookie);
        request.push_str("\r\n");
    }
    let body = if let Some((body, content_type)) = write {
        if let Some(content_type) = content_type {
            request.push_str(&format!("Content-Type: {content_type}\r\n"));
        }
        if let Some(write_origin) = write_origin.or_else(|| (!preserve_document_origin).then_some(origin.as_str())) {
            request.push_str(&format!("Origin: {write_origin}\r\n"));
        }
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        body
    } else {
        &[]
    };
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(body);
    check(until, cancel)?;
    let writing = write.is_some();
    let mut dispatched = false;
    let result = (|| {
        send(
            &mut connection,
            &bytes,
            until,
            cancel,
            before_send,
            &mut dispatched,
        )?;
        let mode = if matches!(method, Method::Head) {
            ResponseMode::Head
        } else {
            ResponseMode::Fetch
        };
        let reader = BufReader::new(connection);
        match response_limit {
            Some(limit) => http::read_response_bounded(reader, until, cancel, mode, limit),
            None => http::read_response(reader, until, cancel, mode),
        }
    })();
    if result.as_ref().is_err_and(|error| *error == Error::Transport) {
        warnings::note_cause(warnings::TRANSPORT_FAILURE);
    }
    // Once an approved write is handed to transport, even the first failed send
    // could have transferred data. Never retry or report it as safely unexecuted.
    if writing && dispatched {
        result.map_err(|_| Error::WriteUncertain)
    } else {
        result
    }
}

fn send(
    stream: &mut impl Write,
    mut bytes: &[u8],
    until: Instant,
    cancel: &AtomicBool,
    before_send: impl FnOnce() -> Result<()>,
    dispatched: &mut bool,
) -> Result<()> {
    check(until, cancel)?;
    before_send()?;
    check(until, cancel)?;
    while !bytes.is_empty() {
        *dispatched = true;
        match stream.write(bytes) {
            Ok(0) => return Err(Error::Transport),
            Ok(amount) => bytes = &bytes[amount..],
            Err(error) if temporary(&error) => {}
            Err(_) => return Err(Error::Transport),
        }
        check(until, cancel)?;
    }
    loop {
        check(until, cancel)?;
        match stream.flush() {
            Ok(()) => return Ok(()),
            Err(error) if temporary(&error) => {}
            Err(_) => return Err(Error::Transport),
        }
    }
}

fn temporary(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::{Ipv4Addr, Shutdown, TcpListener};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BUDGET: Duration = Duration::from_secs(5);
    const BODY: &[u8] = b"field=a%20b&other=1";

    fn site(scheme: &str) -> (TcpListener, Scope, Url) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("{scheme}://{}", listener.local_addr().unwrap());
        let scope = Scope::new(&crate::BrowserOptions {
            allowed_origins: vec![origin.clone()],
            allow_loopback: true,
            ..Default::default()
        })
        .unwrap();
        let url = scope.route(&format!("{origin}/submit"), true).unwrap();
        (listener, scope, url)
    }

    fn take_connection(listener: &TcpListener) -> TcpStream {
        let until = Instant::now() + BUDGET;
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(BUDGET)).unwrap();
                    return stream;
                }
                Err(error) if temporary(&error) && Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => panic!("expected a fixture connection: {result:?}"),
            }
        }
    }

    fn assert_no_connection(listener: &TcpListener) {
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    fn post(scope: &Scope, url: &Url, cancel: &AtomicBool) -> Result<Response> {
        fetch(
            scope,
            url,
            Method::Write {
                verb: "POST",
                body: BODY,
                content_type: Some(FORM_CONTENT_TYPE),
            },
            None,
            Instant::now() + BUDGET,
            cancel,
        )
    }

    #[test]
    fn guarded_json_post_preserves_exact_bytes_and_synthesizes_one_origin() {
        let (listener, scope, url) = site("http");
        let origin = url.origin().ascii_serialization();
        let body = r#"{"note":"承認する"}"#.as_bytes();
        let headers = serde_json::json!({ "origin": origin, "accept": "application/json" });
        std::thread::scope(|threads| {
            let fixture = threads.spawn(|| {
                let mut reader = BufReader::new(take_connection(&listener));
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                assert!(headers.contains("\r\nContent-Type: application/json\r\n"));
                assert_eq!(
                    headers.lines().filter(|line| line.to_ascii_lowercase().starts_with("origin:")).collect::<Vec<_>>(),
                    [format!("Origin: {origin}")]
                );
                let mut sent = vec![0; body.len()];
                reader.read_exact(&mut sent).unwrap();
                assert_eq!(sent, body);
                reader.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}").unwrap();
            });
            let response = fetch_with_guard(
                &scope,
                &url,
                Method::Write { verb: "POST", body, content_type: Some("application/json") },
                Some(&headers),
                Instant::now() + BUDGET,
                &AtomicBool::new(false),
                || Ok(()),
            ).unwrap();
            assert_eq!(response.body, b"{}");
            fixture.join().unwrap();
        });
        assert_no_connection(&listener);
    }

    #[test]
    fn invalid_json_or_foreign_origin_never_connects() {
        let (listener, scope, url) = site("http");
        for (body, headers, error) in [
            (b"{}".as_slice(), Some(serde_json::json!({ "Origin": "http://other.example" })), Error::Denied),
            (b"invalid".as_slice(), None, Error::InvalidInput),
        ] {
            assert_eq!(fetch(
                &scope,
                &url,
                Method::Write { verb: "POST", body, content_type: Some("application/json") },
                headers.as_ref(),
                Instant::now() + BUDGET,
                &AtomicBool::new(false),
            ).err(), Some(error));
        }
        assert_no_connection(&listener);
    }

    fn proxy_fixture(scope: &mut Scope, scheme: &str) -> TcpListener {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        scope.proxy = Some(
            BrowserProxy::parse(
                &format!("{scheme}://{}", listener.local_addr().unwrap()),
                true,
            )
            .unwrap(),
        );
        listener
    }

    #[test]
    fn configured_proxy_forwards_one_pinned_http_post_without_a_direct_retry() {
        let (origin, mut scope, url) = site("http");
        let proxy = proxy_fixture(&mut scope, "http");
        let target = origin.local_addr().unwrap();
        std::thread::scope(|threads| {
            let fixture = threads.spawn(|| {
                let mut reader = BufReader::new(take_connection(&proxy));
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                assert!(headers.starts_with(&format!("POST http://{target}/submit HTTP/1.1\r\n")));
                assert!(headers.contains(&format!("\r\nHost: {target}\r\n")));
                let mut body = [0; BODY.len()];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(body.as_slice(), BODY);
                // A lost proxy response must report uncertainty once and must not retry the POST.
            });
            assert_eq!(
                post(&scope, &url, &AtomicBool::new(false)).err(),
                Some(Error::WriteUncertain)
            );
            fixture.join().unwrap();
        });
        assert_no_connection(&proxy);
        assert_no_connection(&origin);
    }

    #[test]
    fn configured_proxy_never_receives_cancelled_or_unvetted_requests() {
        let (origin, mut scope, url) = site("http");
        let proxy = proxy_fixture(&mut scope, "http");
        assert_eq!(
            post(&scope, &url, &AtomicBool::new(true)).err(),
            Some(Error::Cancelled)
        );
        let unvetted = Url::parse("http://192.168.0.6/submit").unwrap();
        assert_eq!(
            post(&scope, &unvetted, &AtomicBool::new(false)).err(),
            Some(Error::Denied)
        );
        assert_no_connection(&proxy);
        assert_no_connection(&origin);
    }

    #[test]
    fn configured_https_proxy_verifies_transport_before_sending_a_request() {
        let (origin, mut scope, url) = site("http");
        let proxy = proxy_fixture(&mut scope, "https");
        std::thread::scope(|threads| {
            let fixture = threads.spawn(|| {
                let mut stream = take_connection(&proxy);
                let mut initial = [0; 4096];
                let read = stream.read(&mut initial).unwrap();
                assert!(
                    read > 0 && initial[0] == 0x16,
                    "expected TLS ClientHello for proxy"
                );
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .unwrap();
                stream.shutdown(Shutdown::Write).unwrap();
                let mut seen = initial[..read].to_vec();
                stream.read_to_end(&mut seen).unwrap();
                assert!(!seen.windows(BODY.len()).any(|window| window == BODY));
            });
            assert_eq!(
                post(&scope, &url, &AtomicBool::new(false)).err(),
                Some(Error::Transport)
            );
            fixture.join().unwrap();
        });
        assert_no_connection(&proxy);
        assert_no_connection(&origin);
    }

    #[test]
    fn pre_cancelled_post_never_reaches_the_listener() {
        let (listener, scope, url) = site("http");
        assert_eq!(
            post(&scope, &url, &AtomicBool::new(true)).err(),
            Some(Error::Cancelled)
        );
        assert_no_connection(&listener);
    }

    #[test]
    fn lost_response_after_one_accepted_post_reports_write_uncertain() {
        let (listener, scope, url) = site("http");
        std::thread::scope(|threads| {
            let fixture = threads.spawn(|| {
                let mut reader = BufReader::new(take_connection(&listener));
                let mut headers = String::new();
                loop {
                    let previous = headers.len();
                    assert!(reader.read_line(&mut headers).unwrap() != 0);
                    if &headers[previous..] == "\r\n" {
                        break;
                    }
                }
                let mut body = [0; BODY.len()];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(body.as_slice(), BODY);
                assert!(headers.starts_with("POST /submit HTTP/1.1\r\n"));
                assert!(headers.contains(&format!("Content-Length: {}\r\n", BODY.len())));
                assert!(headers.contains("Content-Type: application/x-www-form-urlencoded\r\n"));
                // Closing without a response leaves the approved write's outcome unknown.
            });
            assert_eq!(
                post(&scope, &url, &AtomicBool::new(false)).err(),
                Some(Error::WriteUncertain)
            );
            fixture.join().unwrap();
            assert_no_connection(&listener);
        });
    }

    #[test]
    fn invalid_tls_handshake_never_falls_back_to_plaintext_http() {
        for invalid in [
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".as_slice(),
            &[0x16, 0x03, 0x03, 0x00, 0x02, 0x0e, 0x00],
        ] {
            let (listener, scope, url) = site("https");
            std::thread::scope(|threads| {
                let fixture = threads.spawn(|| {
                    let mut stream = take_connection(&listener);
                    let mut initial = [0; 4096];
                    let read = stream.read(&mut initial).unwrap();
                    assert!(read > 0 && initial[0] == 0x16, "expected TLS ClientHello");
                    stream.write_all(invalid).unwrap();
                    stream.shutdown(Shutdown::Write).unwrap();
                    let mut seen = initial[..read].to_vec();
                    stream.read_to_end(&mut seen).unwrap();
                    for marker in [b"POST ".as_slice(), b"HTTP/1.1".as_slice(), BODY] {
                        assert!(!seen.windows(marker.len()).any(|window| window == marker));
                    }
                });
                assert_eq!(
                    post(&scope, &url, &AtomicBool::new(false)).err(),
                    Some(Error::Transport)
                );
                fixture.join().unwrap();
                assert_no_connection(&listener);
            });
        }
    }

    #[test]
    fn denied_authorization_writes_nothing_to_the_accepted_socket() {
        let (listener, scope, url) = site("http");
        let checks = AtomicUsize::new(0);
        let result = fetch_with_guard(
            &scope,
            &url,
            Method::Write {
                verb: "POST",
                body: BODY,
                content_type: Some(FORM_CONTENT_TYPE),
            },
            None,
            Instant::now() + BUDGET,
            &AtomicBool::new(false),
            || {
                checks.fetch_add(1, Ordering::Relaxed);
                Err(Error::Denied)
            },
        );
        assert_eq!(result.err(), Some(Error::Denied));
        assert_eq!(checks.load(Ordering::Relaxed), 1);
        assert_eq!(take_connection(&listener).read(&mut [0]).unwrap(), 0);
        assert_no_connection(&listener);
    }

    #[test]
    fn guarded_write_verbs_send_exact_body_and_canonical_headers() {
        let cases: [(&'static str, &[u8], Option<&str>); 4] = [
            ("POST", r#"{"note":"承認する"}"#.as_bytes(), Some("application/json")),
            ("PUT", b"field=a%20b&other=1".as_slice(), Some(FORM_CONTENT_TYPE)),
            ("PATCH", b"plain text".as_slice(), Some("text/plain")),
            ("DELETE", b"".as_slice(), None),
        ];
        for (verb, body, content_type) in cases {
            let (listener, scope, url) = site("http");
            let origin = url.origin().ascii_serialization();
            let headers = serde_json::json!({
                "authorization": "Bearer secret",
                "cookie": "session=1",
                "origin": origin,
            });
            std::thread::scope(|threads| {
                let fixture = threads.spawn(|| {
                    let mut reader = BufReader::new(take_connection(&listener));
                    let mut request = String::new();
                    while !request.ends_with("\r\n\r\n") {
                        assert_ne!(reader.read_line(&mut request).unwrap(), 0);
                    }
                    assert!(request.starts_with(&format!("{verb} /submit HTTP/1.1\r\n")));
                    let origins = request
                        .lines()
                        .filter(|line| line.to_ascii_lowercase().starts_with("origin:"))
                        .collect::<Vec<_>>();
                    assert_eq!(origins, [format!("Origin: {origin}")]);
                    assert!(request.contains(&format!("Content-Length: {}\r\n", body.len())));
                    match content_type {
                        Some(media) => assert!(
                            request.contains(&format!("\r\nContent-Type: {media}\r\n")),
                            "{request}"
                        ),
                        None => assert!(
                            !request.to_ascii_lowercase().contains("content-type:"),
                            "{request}"
                        ),
                    }
                    for name in ["authorization:", "cookie:"] {
                        assert!(!request.to_ascii_lowercase().contains(name), "{request}");
                    }
                    let mut sent = vec![0; body.len()];
                    reader.read_exact(&mut sent).unwrap();
                    assert_eq!(sent, body);
                    reader
                        .get_mut()
                        .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                        .unwrap();
                });
                fetch_with_guard(
                    &scope,
                    &url,
                    Method::Write { verb, body, content_type },
                    Some(&headers),
                    Instant::now() + BUDGET,
                    &AtomicBool::new(false),
                    || Ok(()),
                )
                .unwrap();
                fixture.join().unwrap();
            });
            assert_no_connection(&listener);
        }
    }

    #[test]
    fn invalid_write_verb_or_body_never_connects() {
        let (listener, scope, url) = site("http");
        let json = "{}";
        let cases: &[(&str, &[u8], Option<&str>, Error)] = &[
            ("post", json.as_bytes(), Some("application/json"), Error::Unsupported),
            ("options", json.as_bytes(), Some("application/json"), Error::Unsupported),
            ("", json.as_bytes(), Some("application/json"), Error::Unsupported),
            ("post", b"\xff\xfe".as_slice(), Some("text/plain"), Error::Unsupported),
            ("PUT", b"\xff\xfe".as_slice(), Some("text/plain"), Error::InvalidInput),
            ("PUT", json.as_bytes(), Some("application/xml"), Error::Unsupported),
            ("PUT", b"not json".as_slice(), Some("application/json"), Error::InvalidInput),
            ("PUT", b"x".as_slice(), None, Error::InvalidInput),
            ("PUT", &vec![b'x'; MAX_FORM_BODY + 1], Some(FORM_CONTENT_TYPE), Error::Limit),
            ("PUT", &vec![b'x'; MAX_TEXT_BODY + 1], Some("text/plain"), Error::Limit),
            ("DELETE", &vec![b'x'; MAX_JSON_BODY + 1], Some("application/json"), Error::Limit),
        ];
        for (verb, body, content_type, error) in cases {
            assert_eq!(
                fetch(
                    &scope,
                    &url,
                    Method::Write { verb, body, content_type: *content_type },
                    None,
                    Instant::now() + BUDGET,
                    &AtomicBool::new(false),
                )
                .err(),
                Some(*error),
                "{verb}"
            );
        }
        assert_no_connection(&listener);
    }

    #[test]
    fn non_post_write_dispatch_failure_is_uncertain() {
        let (listener, scope, url) = site("http");
        let checks = AtomicUsize::new(0);
        std::thread::scope(|threads| {
            let fixture = threads.spawn(|| {
                let mut reader = BufReader::new(take_connection(&listener));
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
                }
                assert!(headers.starts_with("DELETE /submit HTTP/1.1\r\n"));
                assert!(headers.contains("Content-Length: 0\r\n"));
                // Closing without a response leaves the dispatched write's outcome unknown.
            });
            assert_eq!(
                fetch_with_guard(
                    &scope,
                    &url,
                    Method::Write { verb: "DELETE", body: b"", content_type: None },
                    None,
                    Instant::now() + BUDGET,
                    &AtomicBool::new(false),
                    || {
                        checks.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    },
                )
                .err(),
                Some(Error::WriteUncertain)
            );
            fixture.join().unwrap();
        });
        assert_eq!(checks.load(Ordering::Relaxed), 1);
        assert_no_connection(&listener);
    }
}
