use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;
use uuid::Uuid;

const BROKER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE: usize = 16_384;

pub struct Broker {
    address: SocketAddr,
    token: String,
    epoch: Uuid,
    server: Uuid,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Approved,
    Denied,
    Expired,
    Consumed,
    Invalidated,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    SiteWrites,
}

#[derive(Clone, Copy)]
pub struct Decision {
    pub status: Status,
    pub grant: Option<Grant>,
}

impl Decision {
    pub fn approved_by_site_grant(self) -> bool {
        self.status == Status::Approved && self.grant == Some(Grant::SiteWrites)
    }
}

#[derive(Deserialize)]
struct Response {
    v: u8,
    request_id: Uuid,
    binding: String,
    expires_at: u64,
    status: Status,
    consumed_now: Option<bool>,
    granted: Option<Grant>,
}

impl Response {
    fn authority(&self, ticket: &Ticket) -> bool {
        self.v == 1
            && self.request_id == ticket.id
            && self.binding == ticket.binding
            && self.expires_at == ticket.expires_at
            && ticket.live()
            && (self.granted.is_none()
                || (ticket.site_grant_offered && self.status != Status::Pending))
    }

    fn decision(&self) -> Decision {
        Decision {
            status: self.status,
            grant: self.granted,
        }
    }
}

pub struct Ticket {
    pub id: Uuid,
    pub expires_at: u64,
    deadline: Instant,
    binding: String,
    site_grant_offered: bool,
}

impl Ticket {
    pub fn new(binding: String) -> Self {
        let ttl = Duration::from_secs(55);
        Self {
            id: Uuid::new_v4(),
            expires_at: now_ms().saturating_add(ttl.as_millis() as u64),
            deadline: Instant::now() + ttl,
            binding,
            site_grant_offered: false,
        }
    }

    pub fn live(&self) -> bool {
        Instant::now() < self.deadline && now_ms() < self.expires_at
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
            .min(Instant::now() + Duration::from_millis(self.expires_at.saturating_sub(now_ms())))
    }

    pub fn limit_to(&mut self, until: Instant) {
        self.deadline = self.deadline.min(until);
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        self.expires_at = self
            .expires_at
            .min(now_ms().saturating_add(remaining.as_millis() as u64));
    }

    pub fn site_grant_offered(&self) -> bool {
        self.site_grant_offered
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Broker {
    pub fn from_settings(
        raw: Option<String>,
        token: Option<String>,
        epoch: Option<String>,
    ) -> Option<Self> {
        let raw = raw?;
        let port = raw.strip_prefix("http://127.0.0.1:")?.trim_end_matches('/');
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let url = Url::parse(&raw).ok()?;
        let token = token?;
        let epoch = epoch?;
        if url.path() != "/"
            || token.len() != 43
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        Some(Self {
            address: (Ipv4Addr::LOCALHOST, url.port()?).into(),
            token,
            epoch: Uuid::parse_str(&epoch).ok()?,
            server: Uuid::new_v4(),
        })
    }

    pub fn create(&self, ticket: &mut Ticket, summary: Value) -> Result<Decision, ()> {
        ticket.site_grant_offered = if let Some(grant) = summary.get("grant") {
            if grant.as_object().is_none_or(|fields| fields.len() != 2)
                || grant["scope"] != "site_writes"
                || summary["action"] != "send_request"
                || summary["surface"] != "browser"
                || summary["risk"] != "consequential"
                || summary["value"]["kind"] == "secret"
                || !grant["origin"]
                    .as_str()
                    .is_some_and(|origin| !origin.is_empty() && summary["origin"] == origin)
            {
                return Err(());
            }
            true
        } else {
            false
        };
        let body = json!({
            "v": 1,
            "request_id": ticket.id,
            "server_id": self.server,
            "control_epoch": self.epoch,
            "binding": ticket.binding,
            "expires_at": ticket.expires_at,
            "summary": summary
        });
        let data = serde_json::to_vec(&body).map_err(|_| ())?;
        let response = self.request("POST", "/v1/requests", ticket, &data)?;
        (response.status == Status::Pending || response.status == Status::Approved)
            .then(|| response.decision())
            .ok_or(())
    }

    pub fn status(&self, ticket: &Ticket) -> Result<Decision, ()> {
        let path = format!("/v1/requests/{}", ticket.id);
        self.request("GET", &path, ticket, &[])
            .map(|response| response.decision())
    }

    pub fn consume(&self, ticket: &Ticket, approved: Decision) -> Result<(), ()> {
        if approved.status != Status::Approved
            || (approved.grant.is_some() && !ticket.site_grant_offered)
        {
            return Err(());
        }
        let path = format!("/v1/requests/{}", ticket.id);
        let response = self.request("DELETE", &path, ticket, &[])?;
        (response.status == Status::Consumed
            && response.consumed_now == Some(true)
            && response.granted == approved.grant)
            .then_some(())
            .ok_or(())
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        ticket: &Ticket,
        body: &[u8],
    ) -> Result<Response, ()> {
        if body.len() > 8192 || !ticket.live() {
            return Err(());
        }
        let deadline = Instant::now() + BROKER_TIMEOUT;
        let mut stream =
            TcpStream::connect_timeout(&self.address, BROKER_TIMEOUT).map_err(|_| ())?;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            self.address,
            self.token,
            body.len()
        );
        stream
            .set_write_timeout(Some(BROKER_TIMEOUT))
            .map_err(|_| ())?;
        stream.write_all(request.as_bytes()).map_err(|_| ())?;
        stream.write_all(body).map_err(|_| ())?;
        let mut data = Vec::new();
        let mut buf = [0_u8; 4096];
        let mut frame = None;
        let body_start = loop {
            let left = deadline.checked_duration_since(Instant::now()).ok_or(())?;
            stream.set_read_timeout(Some(left)).map_err(|_| ())?;
            let count = stream.read(&mut buf).map_err(|_| ())?;
            if count == 0 {
                return Err(());
            }
            let previous = data.len();
            data.extend_from_slice(&buf[..count]);
            if data.len() > MAX_RESPONSE {
                return Err(());
            }
            if frame.is_none() {
                let offset = previous.saturating_sub(3);
                if let Some(boundary) = data[offset..].windows(4).position(|p| p == b"\r\n\r\n") {
                    let boundary = boundary + offset;
                    let start = boundary + 4;
                    let length = response_length(&data[..boundary])?;
                    let end = start
                        .checked_add(length)
                        .filter(|end| *end <= MAX_RESPONSE)
                        .ok_or(())?;
                    frame = Some((start, end));
                }
            }
            if let Some((start, end)) = frame {
                match data.len().cmp(&end) {
                    std::cmp::Ordering::Equal => break start,
                    std::cmp::Ordering::Greater => return Err(()),
                    std::cmp::Ordering::Less => {}
                }
            }
        };
        let response: Response = serde_json::from_slice(&data[body_start..]).map_err(|_| ())?;
        if !response.authority(ticket) {
            return Err(());
        }
        Ok(response)
    }
}

fn response_length(header: &[u8]) -> Result<usize, ()> {
    let mut lines = std::str::from_utf8(header).map_err(|_| ())?.split("\r\n");
    let mut status = lines.next().ok_or(())?.split_whitespace();
    if !matches!(
        (status.next(), status.next()),
        (Some("HTTP/1.0" | "HTTP/1.1"), Some("200" | "201"))
    ) {
        return Err(());
    }
    let mut length = None;
    for line in lines {
        let (key, value) = line.split_once(':').ok_or(())?;
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(());
        }
        if key.eq_ignore_ascii_case("content-length")
            && length
                .replace(value.trim().parse().map_err(|_| ())?)
                .is_some()
        {
            return Err(());
        }
    }
    length.ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    #[test]
    fn framed_broker_response_does_not_wait_for_socket_close() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let broker = Broker {
            address: listener.local_addr().unwrap(),
            token: "test".to_owned(),
            epoch: Uuid::new_v4(),
            server: Uuid::new_v4(),
        };
        let ticket = Ticket::new("binding".to_owned());
        let body = json!({"v":1,"request_id":ticket.id,"binding":ticket.binding,
            "expires_at":ticket.expires_at,"status":"pending"})
        .to_string();
        let (completed, result) = mpsc::channel();
        let reply = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(BROKER_TIMEOUT)).unwrap();
            let mut request = BufReader::new(&stream);
            let mut line = String::new();
            while request.read_line(&mut line).unwrap() != 0 && line != "\r\n" {
                line.clear();
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            result
                .recv_timeout(BROKER_TIMEOUT + Duration::from_secs(1))
                .unwrap();
        });
        let status = broker.status(&ticket);
        completed.send(()).unwrap();
        reply.join().unwrap();
        assert!(matches!(
            status,
            Ok(Decision {
                status: Status::Pending,
                grant: None
            })
        ));
    }

    #[test]
    fn a_site_grant_cannot_authorize_an_unoffered_pending_or_rebound_ticket() {
        let mut ticket = Ticket::new("binding".into());
        let mut response = Response {
            v: 1,
            request_id: ticket.id,
            binding: ticket.binding.clone(),
            expires_at: ticket.expires_at,
            status: Status::Approved,
            consumed_now: None,
            granted: Some(Grant::SiteWrites),
        };
        assert!(!response.authority(&ticket));
        ticket.site_grant_offered = true;
        response.status = Status::Pending;
        assert!(!response.authority(&ticket));
        response.status = Status::Approved;
        assert!(response.authority(&ticket));
        assert!(response.decision().approved_by_site_grant());
        response.binding = "other".into();
        assert!(!response.authority(&ticket));
        response.binding.clone_from(&ticket.binding);
        ticket.limit_to(Instant::now());
        assert!(!response.authority(&ticket));
    }
}
