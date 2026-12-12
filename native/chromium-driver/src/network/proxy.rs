use std::net::SocketAddr;
use std::sync::atomic::AtomicBool;
use std::time::Instant;
use url::{Host, Position, Url};

use super::{Stream, send, temporary};
use crate::{DriverError as Error, Result, check, scope};

const MAX_TUNNEL_HEADERS: usize = 16_384;

/// The user-configured endpoint for the Rust request connector.
/// Chromium's own process and browser context continue using the inert proxy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrowserProxy {
    endpoint: Url,
    connect_by_hostname: bool,
}

impl BrowserProxy {
    pub fn parse(address: &str, connect_by_hostname: bool) -> Result<Self> {
        let authority = address
            .split_once("://")
            .map(|(_, authority)| authority.strip_suffix('/').unwrap_or(authority))
            .ok_or(Error::InvalidInput)?;
        if authority.is_empty() || authority.contains(['/', '@', '?', '#', '\\']) {
            return Err(Error::InvalidInput);
        }
        let endpoint = scope::parse(address)?;
        if endpoint.path() != "/" || endpoint.host().is_none() {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            endpoint,
            connect_by_hostname,
        })
    }

    pub(super) fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    fn check_destination(target: &Url, destination: SocketAddr) -> Result<()> {
        if target.port_or_known_default() != Some(destination.port()) {
            return Err(Error::Denied);
        }
        Ok(())
    }

    pub(super) fn absolute_http_path(
        &self,
        target: &Url,
        destination: SocketAddr,
    ) -> Result<String> {
        Self::check_destination(target, destination)?;
        if target.scheme() != "http" {
            return Err(Error::Denied);
        }
        Ok(format!(
            "http://{destination}{}",
            &target[Position::BeforePath..Position::AfterQuery]
        ))
    }

    fn tunnel_authority(&self, target: &Url, destination: SocketAddr) -> Result<String> {
        Self::check_destination(target, destination)?;
        if target.scheme() != "https" {
            return Err(Error::Denied);
        }
        if self.connect_by_hostname
            && let Some(Host::Domain(domain)) = target.host()
        {
            return Ok(format!("{domain}:{}", destination.port()));
        }
        Ok(destination.to_string())
    }

    pub(super) fn tunnel(
        &self,
        stream: &mut impl Stream,
        target: &Url,
        destination: SocketAddr,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let authority = self.tunnel_authority(target, destination)?;
        let connect = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
        let mut sent = false;
        send(
            stream,
            connect.as_bytes(),
            until,
            cancel,
            || Ok(()),
            &mut sent,
        )?;

        // Read exactly the CONNECT envelope. Bytes after it belong to the target's TLS stream.
        let mut head = Vec::with_capacity(256);
        let mut byte = [0; 1];
        while head.len() < MAX_TUNNEL_HEADERS {
            check(until, cancel)?;
            match stream.read(&mut byte) {
                Ok(0) => return Err(Error::Transport),
                Ok(_) => {
                    head.push(byte[0]);
                    if head.ends_with(b"\r\n\r\n") {
                        return validate_reply(&head);
                    }
                }
                Err(error) if temporary(&error) => {}
                Err(_) => return Err(Error::Transport),
            }
        }
        Err(Error::Limit)
    }
}

fn validate_reply(bytes: &[u8]) -> Result<()> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut reply = httparse::Response::new(&mut headers);
    if reply.parse(bytes) != Ok(httparse::Status::Complete(bytes.len())) {
        return Err(Error::Transport);
    }
    if reply.code != Some(200) {
        return Err(Error::Denied);
    }
    let mut lengths = reply
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("content-length"));
    if lengths.next().is_some_and(|header| header.value != b"0")
        || lengths.next().is_some()
        || reply
            .headers
            .iter()
            .any(|header| header.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Err(Error::Transport);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor, Read, Write};
    use std::time::Duration;

    #[test]
    fn proxy_accepts_only_explicit_http_origins_without_credentials() {
        for good in [
            "http://proxy.example:9000",
            "https://p.example/",
            "http://[::1]:8000/",
        ] {
            assert!(BrowserProxy::parse(good, false).is_ok(), "{good}");
        }
        for bad in [
            "",
            "https://proxy.example?",
            "http://proxy.example/#",
            "http://@proxy.example/",
            "http://user@proxy.example",
            "http://proxy.example/path",
            "http://proxy.example/../",
            " http://proxy.example",
            "http://proxy.example:0",
            "socks5://proxy.example",
        ] {
            assert!(BrowserProxy::parse(bad, true).is_err(), "{bad}");
        }
    }

    #[test]
    fn proxy_pins_plain_http_and_limits_named_connect_to_https() {
        let numeric = BrowserProxy::parse("http://proxy.example", false).unwrap();
        let named = BrowserProxy::parse("https://proxy.example", true).unwrap();
        let http = Url::parse("http://site.example:8080/a%20b?q=%2F#ignored").unwrap();
        let https = Url::parse("https://site.example/a").unwrap();
        assert_eq!(
            named
                .absolute_http_path(&http, "[2001:db8::1]:8080".parse().unwrap())
                .unwrap(),
            "http://[2001:db8::1]:8080/a%20b?q=%2F"
        );
        assert_eq!(
            numeric
                .tunnel_authority(&https, "203.0.113.2:443".parse().unwrap())
                .unwrap(),
            "203.0.113.2:443"
        );
        assert_eq!(
            named
                .tunnel_authority(&https, "203.0.113.2:443".parse().unwrap())
                .unwrap(),
            "site.example:443"
        );
        assert_eq!(
            named.tunnel_authority(&http, "203.0.113.2:8080".parse().unwrap()),
            Err(Error::Denied)
        );
    }

    #[derive(Default)]
    struct Transcript {
        received: Cursor<Vec<u8>>,
        sent: Vec<u8>,
    }

    impl Read for Transcript {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            self.received.read(into)
        }
    }

    impl Write for Transcript {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.sent.write(data)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn proxy_connect_checks_one_bounded_reply_and_preserves_tunneled_bytes() {
        let proxy = BrowserProxy::parse("http://proxy.example", false).unwrap();
        let target = Url::parse("https://site.example/").unwrap();
        let peer = "[2001:db8::1]:443".parse().unwrap();
        let run = |response: &[u8], cancelled| {
            let mut transcript = Transcript {
                received: Cursor::new(response.to_vec()),
                ..Transcript::default()
            };
            let result = proxy.tunnel(
                &mut transcript,
                &target,
                peer,
                Instant::now() + Duration::from_secs(2),
                &AtomicBool::new(cancelled),
            );
            (result, transcript)
        };
        let (result, mut transcript) =
            run(b"HTTP/1.1 200 Connection Established\r\n\r\nTLS", false);
        assert_eq!(result, Ok(()));
        assert_eq!(
            transcript.sent,
            b"CONNECT [2001:db8::1]:443 HTTP/1.1\r\nHost: [2001:db8::1]:443\r\n\r\n"
        );
        let mut remaining = Vec::new();
        transcript.read_to_end(&mut remaining).unwrap();
        assert_eq!(remaining, b"TLS");
        assert_eq!(
            run(b"HTTP/1.1 407 Denied\r\n\r\n", false).0,
            Err(Error::Denied)
        );
        assert_eq!(
            run(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n", false).0,
            Err(Error::Transport)
        );
        assert_eq!(
            run(&vec![b'x'; MAX_TUNNEL_HEADERS], false).0,
            Err(Error::Limit)
        );
        let (result, transcript) = run(&[], true);
        assert_eq!(result, Err(Error::Cancelled));
        assert!(transcript.sent.is_empty());
    }
}
