use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

const HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 32;
const BODY_BYTES: usize = 65_536;
const RESPONSE_BYTES: usize = 8 * 1024;
const TICKET_PATH: &str = "/v1/requests/";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Reject {
    BadRequest,
    Forbidden,
    NotFound,
    Timeout,
    Expectation,
    HeadersTooLarge,
    Unavailable,
}

impl Reject {
    fn response(self) -> Response {
        let (status, message) = match self {
            Self::BadRequest => (400, "invalid request"),
            Self::Forbidden => (403, "forbidden"),
            Self::NotFound => (404, "not found"),
            Self::Timeout => (408, "request timed out"),
            Self::Expectation => (417, "expectation failed"),
            Self::HeadersTooLarge => (431, "headers too large"),
            Self::Unavailable => (503, "approval broker unavailable"),
        };
        Response {
            status,
            body: json!({ "error": message }).to_string().into_bytes(),
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Request {
    Create { payload: String },
    Status { id: String },
    Consume { id: String },
    Unsupported { id: String },
}

#[derive(Debug)]
enum Route {
    Create,
    Item(String),
}

#[derive(Debug)]
struct Head {
    generation: u64,
    route: Route,
    method: String,
    length: usize,
}

pub(super) struct Frame {
    pub(super) generation: u64,
    pub(super) request: Request,
    pub(super) head_request: bool,
}

fn single<'a>(headers: &[httparse::Header<'a>], name: &str) -> Result<Option<&'a [u8]>, Reject> {
    let mut matches = headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name));
    let value = matches.next().map(|header| header.value);
    if matches.next().is_some() {
        return Err(Reject::BadRequest);
    }
    Ok(value)
}

fn present(headers: &[httparse::Header<'_>], name: &str) -> bool {
    headers
        .iter()
        .any(|header| header.name.eq_ignore_ascii_case(name))
}

fn ticket_id(path: &str) -> Option<&str> {
    let prefix = path.get(..TICKET_PATH.len())?;
    let id = &path[TICKET_PATH.len()..];
    let bytes = id.as_bytes();
    if !prefix.eq_ignore_ascii_case(TICKET_PATH)
        || bytes.len() != 36
        || !matches!(bytes[14], b'1'..=b'8')
        || !matches!(bytes[19].to_ascii_lowercase(), b'8' | b'9' | b'a' | b'b')
    {
        return None;
    }
    let parsed = uuid::Uuid::parse_str(id).ok()?;
    parsed
        .hyphenated()
        .to_string()
        .eq_ignore_ascii_case(id)
        .then_some(id)
}

fn content_length(value: &[u8]) -> Result<usize, Reject> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(Reject::BadRequest);
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|digits| digits.parse::<usize>().ok())
        .filter(|&length| length <= BODY_BYTES)
        .ok_or(Reject::BadRequest)
}

fn parse_head(
    bytes: &[u8],
    authority: &str,
    authorize: impl FnOnce(&[u8]) -> Option<u64>,
) -> Result<Head, Reject> {
    if bytes.iter().enumerate().any(|(index, &byte)| match byte {
        b'\n' => index
            .checked_sub(1)
            .is_none_or(|before| bytes[before] != b'\r'),
        b'\r' => bytes.get(index + 1) != Some(&b'\n'),
        _ => false,
    }) {
        return Err(Reject::BadRequest);
    }
    let mut storage = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut storage);
    match request.parse(bytes) {
        Ok(httparse::Status::Complete(consumed)) if consumed == bytes.len() => {}
        Err(httparse::Error::TooManyHeaders) => return Err(Reject::HeadersTooLarge),
        _ => return Err(Reject::BadRequest),
    }
    let headers = request.headers;
    if single(headers, "host")? != Some(authority.as_bytes()) || present(headers, "origin") {
        return Err(Reject::Forbidden);
    }
    let bearer = single(headers, "authorization")?
        .and_then(|value| value.strip_prefix(b"Bearer "))
        .ok_or(Reject::Forbidden)?;
    let generation = authorize(bearer).ok_or(Reject::Forbidden)?;
    let method = request.method.ok_or(Reject::BadRequest)?;
    let path = request.path.ok_or(Reject::BadRequest)?;
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return Err(Reject::BadRequest);
    }
    let route = if method == "POST" && path == "/v1/requests" {
        Route::Create
    } else {
        Route::Item(ticket_id(path).ok_or(Reject::NotFound)?.to_owned())
    };
    if present(headers, "transfer-encoding") || present(headers, "upgrade") {
        return Err(Reject::BadRequest);
    }
    if present(headers, "expect") {
        return Err(Reject::Expectation);
    }
    let declared = single(headers, "content-length")?
        .map(content_length)
        .transpose()?;
    let length = match route {
        Route::Create
            if single(headers, "content-type")? == Some(b"application/json")
                && declared.is_some_and(|length| length > 0) =>
        {
            declared.unwrap_or_default()
        }
        Route::Create => return Err(Reject::BadRequest),
        Route::Item(_) if declared.unwrap_or_default() == 0 => 0,
        Route::Item(_) => return Err(Reject::BadRequest),
    };
    Ok(Head {
        generation,
        route,
        method: method.to_owned(),
        length,
    })
}

pub(super) fn remaining(deadline: Instant) -> Result<Duration, Reject> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or(Reject::Timeout)
}

fn read_piece(
    stream: &mut TcpStream,
    bytes: &mut [u8],
    deadline: Instant,
) -> Result<usize, Reject> {
    loop {
        stream
            .set_read_timeout(Some(remaining(deadline)?))
            .map_err(|_| Reject::Unavailable)?;
        match stream.read(bytes) {
            Ok(count) => return Ok(count),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(Reject::Timeout);
            }
            Err(_) => return Err(Reject::BadRequest),
        }
    }
}

pub(super) fn read(
    stream: &mut TcpStream,
    deadline: Instant,
    authority: &str,
    authorize: impl FnOnce(&[u8]) -> Option<u64>,
) -> Result<Frame, Reject> {
    let mut data = Vec::new();
    let mut chunk = [0_u8; 4096];
    let body_at = loop {
        let count = read_piece(stream, &mut chunk, deadline)?;
        if count == 0 {
            return Err(Reject::BadRequest);
        }
        let offset = data.len().saturating_sub(3);
        data.extend_from_slice(&chunk[..count]);
        if let Some(pos) = data[offset..]
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
        {
            break offset + pos + 4;
        }
        if data.len() >= HEADER_BYTES {
            return Err(Reject::HeadersTooLarge);
        }
    };
    if body_at > HEADER_BYTES {
        return Err(Reject::HeadersTooLarge);
    }
    let head = parse_head(&data[..body_at], authority, authorize)?;
    let end = body_at + head.length;
    if data.len() > end {
        return Err(Reject::BadRequest);
    }
    while data.len() < end {
        let length = (end - data.len()).min(chunk.len());
        let count = read_piece(stream, &mut chunk[..length], deadline)?;
        if count == 0 {
            return Err(Reject::BadRequest);
        }
        data.extend_from_slice(&chunk[..count]);
    }
    let request = match head.route {
        Route::Create => Request::Create {
            payload: String::from_utf8_lossy(&data[body_at..]).into_owned(),
        },
        Route::Item(id) => match head.method.as_str() {
            "GET" => Request::Status { id },
            "DELETE" => Request::Consume { id },
            _ => Request::Unsupported { id },
        },
    };
    Ok(Frame {
        generation: head.generation,
        request,
        head_request: head.method == "HEAD",
    })
}

pub(super) struct Response {
    status: u16,
    body: Vec<u8>,
}

impl Response {
    pub(super) fn from_owner(status: u16, body: Value) -> Result<Self, Reject> {
        if !matches!(status, 200 | 201 | 400 | 403 | 404 | 405 | 408 | 409 | 429)
            || !body.is_object()
        {
            return Err(Reject::Unavailable);
        }
        let body = serde_json::to_vec(&body).map_err(|_| Reject::Unavailable)?;
        if body.len() > RESPONSE_BYTES {
            return Err(Reject::Unavailable);
        }
        Ok(Self { status, body })
    }
}

pub(super) fn write(
    stream: &mut TcpStream,
    deadline: Instant,
    response: Result<Response, Reject>,
    head_request: bool,
) {
    let response = response.unwrap_or_else(Reject::response);
    let reason = match response.status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        417 => "Expectation Failed",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    };
    let allow = if response.status == 405 {
        "Allow: GET, POST, DELETE\r\n"
    } else {
        ""
    };
    let header = format!(
        "HTTP/1.1 {} {reason}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{allow}\r\n",
        response.status,
        response.body.len()
    );
    let mut data = header.into_bytes();
    if !head_request {
        data.extend_from_slice(&response.body);
    }
    let mut rest = data.as_slice();
    while !rest.is_empty() {
        let Ok(left) = remaining(deadline) else {
            return;
        };
        if stream.set_write_timeout(Some(left)).is_err() {
            return;
        }
        match stream.write(rest) {
            Ok(0) => return,
            Ok(count) => rest = &rest[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
#[path = "wire/tests.rs"]
mod tests;
