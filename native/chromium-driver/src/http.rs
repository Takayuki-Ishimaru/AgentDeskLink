use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use url::Url;

use crate::{DriverError as Error, Result, check};

const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const POLL: std::time::Duration = std::time::Duration::from_millis(100);

pub(crate) struct Route {
    pub url: Url,
    address: SocketAddr,
}

impl Route {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        if input.len() > 4096 || input.chars().any(char::is_control) || input.trim() != input {
            return Err(Error::InvalidInput);
        }
        let authority = input
            .strip_prefix("http://")
            .and_then(|rest| rest.split(['/', '?', '#']).next())
            .ok_or(Error::Denied)?;
        // Parse the spelling too: URL parsers accept DNS aliases and legacy IPv4 number forms.
        let literal = if let Some(rest) = authority.strip_prefix('[') {
            let (host, suffix) = rest.split_once(']').ok_or(Error::Denied)?;
            if !suffix.is_empty() && !suffix.starts_with(':') {
                return Err(Error::Denied);
            }
            host
        } else {
            authority.split(':').next().ok_or(Error::Denied)?
        };
        let ip: IpAddr = literal.parse().map_err(|_| Error::Denied)?;
        let url = Url::parse(input).map_err(|_| Error::InvalidInput)?;
        let port = url.port_or_known_default().ok_or(Error::Denied)?;
        if !ip.is_loopback()
            || port == 0
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::Denied);
        }
        let parsed_ip: IpAddr = match url.host() {
            Some(url::Host::Ipv4(host)) => host.into(),
            Some(url::Host::Ipv6(host)) => host.into(),
            _ => return Err(Error::Denied),
        };
        if parsed_ip != ip {
            return Err(Error::Denied);
        }
        Ok(Self {
            url,
            address: SocketAddr::new(ip, port),
        })
    }

    pub(crate) fn same_origin(&self, other: &Self) -> bool {
        self.address == other.address
    }
}

pub(crate) struct Document {
    pub content_type: String,
    pub status: u16,
    pub body: Vec<u8>,
}

pub(crate) fn fetch(route: &Route, until: Instant, cancel: &AtomicBool) -> Result<Document> {
    check(until, cancel)?;
    let timeout = until
        .saturating_duration_since(Instant::now())
        .min(std::time::Duration::from_secs(1));
    let socket = TcpStream::connect_timeout(&route.address, timeout);
    check(until, cancel)?;
    let mut socket = socket.map_err(io_error)?;
    socket.set_read_timeout(Some(POLL)).map_err(io_error)?;
    socket.set_write_timeout(Some(POLL)).map_err(io_error)?;
    let origin = route.url.origin().ascii_serialization();
    let host = origin.strip_prefix("http://").ok_or(Error::Denied)?;
    let path = &route.url[url::Position::BeforePath..];
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nAccept-Encoding: identity\r\nAccept: text/html, text/plain\r\n\r\n"
    );
    let mut remaining = request.as_bytes();
    while !remaining.is_empty() {
        check(until, cancel)?;
        match socket.write(remaining) {
            Ok(0) => return Err(Error::Transport),
            Ok(written) => remaining = &remaining[written..],
            Err(error) if temporary(&error) => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    read_document(BufReader::new(socket), until, cancel)
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ResponseMode {
    Legacy,
    Fetch,
    Head,
    Update,
}

pub(crate) struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub(crate) struct ResponseHead {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    length: Option<usize>,
    chunked: bool,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn read_document(input: impl BufRead, until: Instant, cancel: &AtomicBool) -> Result<Document> {
    let response = read_response(input, until, cancel, ResponseMode::Legacy)?;
    let content_type = response
        .header("content-type")
        .ok_or(Error::Unsupported)?
        .to_owned();
    Ok(Document {
        content_type,
        status: response.status,
        body: response.body,
    })
}

pub(crate) fn read_response(
    input: impl BufRead,
    until: Instant,
    cancel: &AtomicBool,
    mode: ResponseMode,
) -> Result<Response> {
    read_response_bounded(input, until, cancel, mode, usize::MAX)
}

pub(crate) fn read_response_bounded(
    mut input: impl BufRead,
    until: Instant,
    cancel: &AtomicBool,
    mode: ResponseMode,
    limit: usize,
) -> Result<Response> {
    let head = read_response_head(&mut input, until, cancel, mode)?;
    let mut body = Vec::new();
    if mode != ResponseMode::Head && !matches!(head.status, 204 | 205 | 304) {
        let max_body = if mode == ResponseMode::Legacy {
            MAX_BODY
        } else {
            4 * MAX_BODY
        };
        stream_body(&mut input, &head, &mut body, max_body.min(limit), until, cancel)?;
    }
    Ok(Response {
        status: head.status,
        headers: head.headers,
        body,
    })
}

#[cfg(test)]
mod response_budget_tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn cumulative_limit_is_enforced_before_fixed_and_chunked_body_reads() {
        const FIXED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndata";
        const CHUNKED: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nda\r\n2\r\nta\r\n0\r\n\r\n";
        let cancel = AtomicBool::new(false);
        let until = Instant::now() + std::time::Duration::from_secs(1);
        for response in [FIXED, CHUNKED] {
            assert!(matches!(
                read_response_bounded(Cursor::new(response), until, &cancel, ResponseMode::Fetch, 3),
                Err(Error::Limit)
            ));
            assert_eq!(
                read_response_bounded(Cursor::new(response), until, &cancel, ResponseMode::Fetch, 4)
                    .unwrap().body,
                b"data"
            );
        }
    }
}

pub(crate) fn read_update_response(
    mut input: impl BufRead,
    output: &mut impl Write,
    max_body: usize,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<ResponseHead> {
    let head = read_response_head(&mut input, until, cancel, ResponseMode::Update)?;
    if (200..300).contains(&head.status) {
        if head.status == 206 || head.headers.iter().any(|(key, _)| key == "content-range") {
            return Err(Error::Unsupported);
        }
        if !matches!(head.status, 204 | 205) {
            stream_body(&mut input, &head, output, max_body, until, cancel)?;
        }
    }
    Ok(head)
}

fn read_response_head(
    input: &mut impl BufRead,
    until: Instant,
    cancel: &AtomicBool,
    mode: ResponseMode,
) -> Result<ResponseHead> {
    let mut raw = Vec::new();
    loop {
        let limit = MAX_HEADERS.checked_sub(raw.len()).ok_or(Error::Limit)?;
        let line = read_line(input, limit, until, cancel)?;
        raw.extend_from_slice(&line);
        if line == b"\r\n" {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    if !response
        .parse(&raw)
        .map_err(|_| Error::Transport)?
        .is_complete()
    {
        return Err(Error::Transport);
    }
    let status = response.code.ok_or(Error::Transport)?;
    if mode == ResponseMode::Legacy && (300..400).contains(&status) {
        return Err(Error::Denied);
    }
    if mode == ResponseMode::Legacy && matches!(status, 204 | 205) {
        // The caller decides whether the document on screen stays.
        crate::warnings::set_reason(crate::warnings::NO_CONTENT);
    }
    if !(200..600).contains(&status)
        || (mode == ResponseMode::Legacy && matches!(status, 204 | 205))
    {
        return Err(Error::Unsupported);
    }
    let mut content_type = None;
    let mut length = None;
    let mut chunked = false;
    let mut received_headers = Vec::with_capacity(response.headers.len());
    for header in response.headers.iter() {
        let name = header.name.to_ascii_lowercase();
        let value = std::str::from_utf8(header.value)
            .map_err(|_| Error::Unsupported)?
            .trim();
        if value
            .chars()
            .any(|character| character.is_control() && character != '\t')
        {
            return Err(Error::Transport);
        }
        match name.as_str() {
            "content-type" => {
                if content_type.replace(value).is_some() {
                    return Err(Error::Unsupported);
                }
            }
            "content-length" => {
                if length.is_some() {
                    return Err(Error::Transport);
                }
                length = Some(value.parse::<usize>().map_err(|_| Error::Limit)?);
            }
            "transfer-encoding" => {
                if chunked || !value.eq_ignore_ascii_case("chunked") {
                    return Err(Error::Unsupported);
                }
                chunked = true;
            }
            "content-encoding"
                if !value.eq_ignore_ascii_case("identity")
                    && (mode != ResponseMode::Update || (200..300).contains(&status)) =>
            {
                return Err(Error::Unsupported);
            }
            _ => {}
        }
        received_headers.push((name, value.to_owned()));
    }
    if mode == ResponseMode::Legacy {
        let media_type = content_type
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .ok_or(Error::Unsupported)?;
        if !["text/html", "text/plain"]
            .iter()
            .any(|kind| media_type.eq_ignore_ascii_case(kind))
        {
            return Err(Error::Unsupported);
        }
    }
    Ok(ResponseHead {
        status,
        headers: received_headers,
        length,
        chunked,
    })
}

fn stream_body(
    input: &mut impl BufRead,
    head: &ResponseHead,
    output: &mut impl Write,
    mut budget: usize,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<()> {
    if head.chunked {
        if head.length.is_some() {
            return Err(Error::Transport);
        }
        loop {
            let line = read_line(input, 256, until, cancel)?;
            let count = line[..line.len() - 2]
                .split(|byte| *byte == b';')
                .next()
                .ok_or(Error::Transport)?;
            let count = std::str::from_utf8(count)
                .ok()
                .and_then(|s| usize::from_str_radix(s, 16).ok())
                .ok_or(Error::Transport)?;
            if count == 0 {
                let mut budget = MAX_HEADERS;
                loop {
                    let trailer = read_line(input, budget, until, cancel)?;
                    budget -= trailer.len();
                    if trailer == b"\r\n" {
                        break;
                    }
                }
                break;
            }
            budget = budget.checked_sub(count).ok_or(Error::Limit)?;
            read_exact(input, output, count, until, cancel)?;
            if read_line(input, 2, until, cancel)? != b"\r\n" {
                return Err(Error::Transport);
            }
        }
    } else if let Some(length) = head.length {
        if length > budget {
            return Err(Error::Limit);
        }
        read_exact(input, output, length, until, cancel)?;
    } else {
        loop {
            check(until, cancel)?;
            let data = match input.fill_buf() {
                Ok(data) => data,
                Err(error) if temporary(&error) => continue,
                Err(error) => return Err(io_error(error)),
            };
            if data.is_empty() {
                break;
            }
            budget = budget.checked_sub(data.len()).ok_or(Error::Limit)?;
            output.write_all(data).map_err(|_| Error::Transport)?;
            let length = data.len();
            input.consume(length);
        }
    }
    Ok(())
}

fn read_line(
    input: &mut impl BufRead,
    limit: usize,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    loop {
        check(until, cancel)?;
        let bytes = match input.fill_buf() {
            Ok([]) => return Err(Error::Transport),
            Ok(bytes) => bytes,
            Err(error) if temporary(&error) => continue,
            Err(error) => return Err(io_error(error)),
        };
        let newline = bytes.iter().position(|byte| *byte == b'\n');
        let size = newline.map_or(bytes.len(), |index| index + 1);
        if output.len() + size > limit {
            return Err(Error::Limit);
        }
        output.extend_from_slice(&bytes[..size]);
        input.consume(size);
        if newline.is_some() {
            return if output.ends_with(b"\r\n") {
                Ok(output)
            } else {
                Err(Error::Transport)
            };
        }
    }
}

fn read_exact(
    input: &mut impl BufRead,
    output: &mut impl Write,
    mut count: usize,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<()> {
    while count != 0 {
        check(until, cancel)?;
        let bytes = match input.fill_buf() {
            Ok([]) => return Err(Error::Transport),
            Ok(bytes) => bytes,
            Err(error) if temporary(&error) => continue,
            Err(error) => return Err(io_error(error)),
        };
        let size = bytes.len().min(count);
        output
            .write_all(&bytes[..size])
            .map_err(|_| Error::Transport)?;
        input.consume(size);
        count -= size;
    }
    Ok(())
}

fn temporary(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn io_error(error: io::Error) -> Error {
    if temporary(&error) {
        Error::Timeout
    } else {
        Error::Transport
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(2)
    }

    #[test]
    fn update_bodies_stream_to_a_sink_under_one_byte_budget() {
        let cancel = AtomicBool::new(false);
        let mut output = Vec::new();
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n";
        let head = read_update_response(&chunked[..], &mut output, 4, deadline(), &cancel).unwrap();
        assert_eq!(head.status, 200);
        assert_eq!(output, b"abcd");
        output.clear();
        assert!(matches!(
            read_update_response(&chunked[..], &mut output, 3, deadline(), &cancel),
            Err(Error::Limit)
        ));
        assert_eq!(output, b"ab");
        output.clear();
        let named = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd";
        assert!(matches!(
            read_update_response(&named[..], &mut output, 3, deadline(), &cancel),
            Err(Error::Limit)
        ));
        assert!(output.is_empty());
    }

    #[test]
    fn updates_skip_redirect_bodies_and_reject_range_or_cancelled_responses() {
        let cancel = AtomicBool::new(false);
        let mut output = Vec::new();
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Encoding: gzip\r\nContent-Length: 500\r\n\r\n";
        let head =
            read_update_response(&redirect[..], &mut output, 10, deadline(), &cancel).unwrap();
        assert_eq!(head.status, 302);
        assert!(output.is_empty());
        let range = b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1/8\r\nContent-Length: 2\r\n\r\nab";
        assert!(matches!(
            read_update_response(&range[..], &mut output, 4, deadline(), &cancel),
            Err(Error::Unsupported)
        ));
        assert!(matches!(
            read_update_response(
                &range[..],
                &mut output,
                4,
                deadline(),
                &AtomicBool::new(true)
            ),
            Err(Error::Cancelled)
        ));
        assert!(output.is_empty());
    }

    #[test]
    fn only_literal_loopback_http_origins_are_eligible() {
        for url in [
            "https://127.0.0.1/",
            "http://localhost/",
            "http://127.1/",
            "http://0x7f000001/",
            "http://192.0.2.1/",
            "file:///test",
            "http://u@127.0.0.1/",
            "http://127.0.0.1/#other",
            "http://127.0.0.1:0/",
        ] {
            assert_eq!(Route::parse(url).err(), Some(Error::Denied), "{url}");
        }
        let local = Route::parse("http://127.0.0.1:8080/path").unwrap();
        assert!(local.same_origin(&Route::parse("http://127.0.0.1:8080/another").unwrap()));
        assert!(!local.same_origin(&Route::parse("http://127.0.0.1:8081/path").unwrap()));
        assert!(Route::parse("http://[::1]:8080/").is_ok());
    }

    #[test]
    fn an_in_flight_socket_request_can_be_cancelled() {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let route =
            Route::parse(&format!("http://{}/stall", listener.local_addr().unwrap())).unwrap();
        let cancel = AtomicBool::new(false);
        std::thread::scope(|threads| {
            let call = threads.spawn(|| fetch(&route, deadline(), &cancel));
            let (socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(&socket).read_line(&mut line).unwrap();
            assert_eq!(line, "GET /stall HTTP/1.1\r\n");
            cancel.store(true, std::sync::atomic::Ordering::Release);
            assert_eq!(call.join().unwrap().err(), Some(Error::Cancelled));
        });
    }

    #[test]
    fn reads_only_bounded_framed_text_responses() {
        let flag = AtomicBool::new(false);
        let result = read_document(&b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nfoo\r\n3\r\nbar\r\n0\r\n\r\n"[..], deadline(), &flag).unwrap();
        assert_eq!(result.body, b"foobar");
        for (response, expected) in [
            (&b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:8080/\r\n\r\n"[..], Error::Denied),
            (&b"HTTP/1.1 200 OK\r\nContent-Type: image/svg+xml\r\nContent-Length: 0\r\n\r\n"[..], Error::Unsupported),
            (&b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2000000\r\n\r\n"[..], Error::Limit),
            (&b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n"[..], Error::Transport),
        ] {
            assert_eq!(read_document(response, deadline(), &flag).err(), Some(expected));
        }
        flag.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            read_document(&b""[..], deadline(), &flag).err(),
            Some(Error::Cancelled)
        );
    }
}
