use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};
use url::{Host, Url};

use crate::{BrowserOptions, BrowserProxy, DriverError as Error, Result, check};

#[derive(Clone)]
pub(crate) struct Scope {
    documents: BTreeSet<String>,
    resources: BTreeSet<String>,
    allow_loopback: bool,
    allow_private_network: bool,
    any_resource_origin: bool,
    pub(crate) proxy: Option<BrowserProxy>,
    /// Origins a top-level navigation of this session may move the binding to (see
    /// `cross_origin`). Empty and `false` for a session that is pinned to its origin.
    reach: BTreeSet<String>,
    reach_any: bool,
    /// Whether a navigation the agent asks for itself (navigate, follow_link) may open an origin
    /// of the reach. Without it only a server redirect leads there.
    direct: bool,
    /// Origins this session was bound to before the current one; it may return to them.
    visited: BTreeSet<String>,
}

impl Scope {
    pub(crate) fn new(options: &BrowserOptions) -> Result<Self> {
        if options.allowed_origins.is_empty()
            || options.allowed_origins.len() + options.resource_origins.len() > 64
        {
            return Err(Error::InvalidInput);
        }
        let origins = |entries: &[String]| {
            entries
                .iter()
                .map(|entry| {
                    let url = parse(entry)?;
                    if url.path() != "/" || url.query().is_some() {
                        return Err(Error::InvalidInput);
                    }
                    Ok(origin(&url))
                })
                .collect::<Result<BTreeSet<_>>>()
        };
        Ok(Self {
            documents: origins(&options.allowed_origins)?,
            resources: origins(&options.resource_origins)?,
            allow_loopback: options.allow_loopback,
            allow_private_network: false,
            any_resource_origin: false,
            proxy: None,
            reach: BTreeSet::new(),
            reach_any: false,
            direct: false,
            visited: BTreeSet::new(),
        })
    }

    /// Lets top-level navigations of the session leave its origin (see `cross_origin`): to any
    /// origin (`any`) or to the listed ones, by a server redirect and, with `direct`, by a
    /// navigation the agent asks for. The address class of every destination is still checked.
    pub(crate) fn admit_navigation(&mut self, origins: &[String], any: bool, direct: bool) -> Result<()> {
        if origins.len() > 64 {
            return Err(Error::InvalidInput);
        }
        let mut reach = BTreeSet::new();
        for entry in origins {
            let url = parse(entry)?;
            if url.path() != "/" || url.query().is_some() {
                return Err(Error::InvalidInput);
            }
            reach.insert(origin(&url));
        }
        self.reach = reach;
        self.reach_any = any;
        self.direct = direct;
        Ok(())
    }

    /// Whether any navigation of this session can change the origin it is bound to.
    pub(crate) fn crosses(&self) -> bool {
        self.reach_any || !self.reach.is_empty() || !self.visited.is_empty()
    }

    /// An origin outside the bound ones that a server redirect of a navigation may lead to.
    pub(crate) fn in_reach(&self, url: &Url) -> bool {
        let key = origin(url);
        self.reach_any || self.reach.contains(&key) || self.visited.contains(&key)
    }

    /// Admission of the document a navigation the agent asked for opens: a bound origin, one the
    /// session was bound to before, or (with `direct`) any origin of the reach.
    pub(crate) fn route_navigation(&self, input: &str) -> Result<Url> {
        let url = parse(input)?;
        let key = origin(&url);
        if !(self.documents.contains(&key)
            || self.visited.contains(&key)
            || self.direct && (self.reach_any || self.reach.contains(&key)))
        {
            return Err(Error::Denied);
        }
        self.class(url)
    }

    /// Admission of one hop of a navigation's redirect chain, and of the request that carries it.
    pub(crate) fn route_redirect(&self, input: &str) -> Result<Url> {
        let url = parse(input)?;
        if !self.documents.contains(&origin(&url)) && !self.in_reach(&url) {
            return Err(Error::Denied);
        }
        self.class(url)
    }

    /// Binds the session to the origin of the document a navigation is about to commit. The
    /// origins it leaves stay reachable for a return. Returns whether the binding changed.
    pub(crate) fn rebind(&mut self, url: &Url) -> bool {
        let key = origin(url);
        if self.documents.contains(&key) {
            return false;
        }
        let left = std::mem::take(&mut self.documents);
        self.visited.extend(left);
        self.visited.remove(&key);
        self.documents.insert(key);
        true
    }

    /// Apply the broad reach grants of a launch. Neither changes the document
    /// origins: navigation and writes stay bound to the granted origins.
    pub(crate) fn widen(&mut self, private_network: bool, any_resource_origin: bool) {
        self.allow_private_network = private_network;
        self.any_resource_origin = any_resource_origin;
    }

    pub(crate) fn route(&self, input: &str, document: bool) -> Result<Url> {
        let url = parse(input)?;
        let key = origin(&url);
        if !self.documents.contains(&key)
            && (document || !(self.any_resource_origin || self.resources.contains(&key)))
        {
            return Err(Error::Denied);
        }
        self.class(url)
    }

    /// The address class of a literal host; names are held to it when they are resolved.
    fn class(&self, url: Url) -> Result<Url> {
        match url.host() {
            Some(Host::Ipv4(address)) => self.address(url.as_str(), address.into())?,
            Some(Host::Ipv6(address)) => self.address(url.as_str(), address.into())?,
            Some(Host::Domain(_)) => {}
            None => return Err(Error::Denied),
        }
        Ok(url)
    }

    pub(crate) fn document_origin(&self, url: &Url) -> bool {
        self.documents.contains(&origin(url))
    }

    fn address(&self, input: &str, ip: IpAddr) -> Result<()> {
        if public_address(ip)
            || (self.allow_loopback && ip.is_loopback() && literal(input) == Some(ip))
            || (self.allow_private_network && private_address(ip))
        {
            Ok(())
        } else {
            Err(Error::Denied)
        }
    }

    pub(crate) fn resolve(
        &self,
        url: &Url,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Vec<SocketAddr>> {
        let addresses = resolve_endpoint(url, until, cancel)?;
        self.validate_addresses(url, addresses)
    }

    fn validate_addresses(&self, url: &Url, addresses: Vec<SocketAddr>) -> Result<Vec<SocketAddr>> {
        if addresses.is_empty() || addresses.len() > 32 {
            return Err(Error::Denied);
        }
        for address in &addresses {
            self.address(url.as_str(), address.ip())?;
        }
        Ok(addresses)
    }
}

pub(crate) fn resolve_endpoint(
    url: &Url,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<SocketAddr>> {
    check(until, cancel)?;
    let port = url.port_or_known_default().ok_or(Error::Denied)?;
    let addresses = match url.host() {
        Some(Host::Ipv4(address)) => vec![SocketAddr::new(address.into(), port)],
        Some(Host::Ipv6(address)) => vec![SocketAddr::new(address.into(), port)],
        Some(Host::Domain(host)) => resolve(host.to_owned(), port, until, cancel)?,
        None => return Err(Error::Denied),
    };
    if addresses.is_empty() || addresses.len() > 32 {
        return Err(Error::Denied);
    }
    Ok(addresses)
}

pub(crate) fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

pub(crate) fn parse(input: &str) -> Result<Url> {
    if input.is_empty()
        || input.len() > 4096
        || input.trim() != input
        || input.chars().any(char::is_control)
        || !(input.starts_with("http://") || input.starts_with("https://"))
        || input.contains('\\')
    {
        return Err(Error::InvalidInput);
    }
    let mut url = Url::parse(input).map_err(|_| Error::InvalidInput)?;
    if url.port_or_known_default().is_none()
        || url.port() == Some(0)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host().is_none()
    {
        return Err(Error::Denied);
    }
    if let Some(host @ (Host::Ipv4(_) | Host::Ipv6(_))) = url.host() {
        let ip: IpAddr = match host {
            Host::Ipv4(ip) => ip.into(),
            Host::Ipv6(ip) => ip.into(),
            _ => unreachable!(),
        };
        if literal(input) != Some(ip) {
            return Err(Error::Denied);
        }
    }
    url.set_fragment(None);
    Ok(url)
}

pub(crate) fn literal(input: &str) -> Option<IpAddr> {
    let authority = input.split_once("://")?.1.split(['/', '?', '#']).next()?;
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']')?.0
    } else {
        authority.split(':').next()?
    };
    host.parse().ok()
}

/// Globally routable unicast addresses: the only class reachable without a
/// loopback or private-network grant.
pub fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !matches!(
                (a, b, c),
                (0 | 10 | 127 | 224..=255, _, _)
                    | (100, 64..=127, _)
                    | (169, 254, _)
                    | (172, 16..=31, _)
                    | (192, 0, 0 | 2)
                    | (192, 31, 196)
                    | (192, 52, 193)
                    | (192, 88, 99)
                    | (192, 168, _)
                    | (192, 175, 48)
                    | (198, 18 | 19, _)
                    | (198, 51, 100)
                    | (203, 0, 113)
            )
        }
        IpAddr::V6(address) => {
            let [a, b, ..] = address.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

/// The ranges the private-network grant covers: RFC 1918, carrier-grade NAT
/// and IPv6 unique-local, including their IPv4-mapped spelling. Loopback,
/// link-local (cloud metadata), unspecified, multicast and reserved ranges are
/// never part of it.
pub fn private_address(ip: IpAddr) -> bool {
    let v4 = |address: std::net::Ipv4Addr| {
        let [a, b, ..] = address.octets();
        matches!((a, b), (10, _) | (172, 16..=31) | (192, 168) | (100, 64..=127))
    };
    match ip {
        IpAddr::V4(address) => v4(address),
        IpAddr::V6(address) => address
            .to_ipv4_mapped()
            .map_or(address.segments()[0] & 0xfe00 == 0xfc00, v4),
    }
}

struct Lookup {
    host: String,
    port: u16,
    reply: SyncSender<Option<Vec<SocketAddr>>>,
}

// One bounded resolver worker prevents OS DNS from blocking the calling request or
// leaking an unbounded number of threads when the system resolver is unavailable.
fn resolver() -> Option<&'static SyncSender<Lookup>> {
    static RESOLVER: OnceLock<Option<SyncSender<Lookup>>> = OnceLock::new();
    RESOLVER
        .get_or_init(|| {
            let (send, receive) = sync_channel::<Lookup>(4);
            std::thread::Builder::new()
                .name("chromium-scoped-dns".into())
                .spawn(move || {
                    for Lookup { host, port, reply } in receive {
                        let addresses = (host.as_str(), port)
                            .to_socket_addrs()
                            .ok()
                            .map(|items| items.take(33).collect());
                        let _ = reply.send(addresses);
                    }
                })
                .ok()
                .map(|_| send)
        })
        .as_ref()
}

fn resolve(
    host: String,
    port: u16,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<SocketAddr>> {
    let (reply, receive) = sync_channel(1);
    resolver()
        .ok_or(Error::Transport)?
        .try_send(Lookup { host, port, reply })
        .map_err(|error| match error {
            TrySendError::Full(_) => Error::Limit,
            TrySendError::Disconnected(_) => Error::Transport,
        })?;
    wait_dns(receive, until, cancel)
}

fn wait_dns(
    receive: Receiver<Option<Vec<SocketAddr>>>,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<SocketAddr>> {
    loop {
        check(until, cancel)?;
        match receive.recv_timeout(
            Duration::from_millis(40).min(until.saturating_duration_since(Instant::now())),
        ) {
            Ok(value) => return value.ok_or(Error::Transport),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => return Err(Error::Transport),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separates_document_and_asset_origins_and_rejects_nonliteral_loopback() {
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![
                "https://site.example".into(),
                "http://127.0.0.1:8080".into(),
            ],
            resource_origins: vec!["https://assets.example:8443".into()],
            allow_loopback: true,
            javascript: true,
        })
        .unwrap();
        assert!(scope.route("https://site.example/page", true).is_ok());
        assert!(
            scope
                .route("https://assets.example:8443/a.js", false)
                .is_ok()
        );
        assert_eq!(
            scope.route("https://assets.example:8443/", true).err(),
            Some(Error::Denied)
        );
        assert_eq!(
            scope.route("https://assets.example/a.js", false).err(),
            Some(Error::Denied)
        );
        assert!(scope.route("http://127.0.0.1:8080/", true).is_ok());
        assert_eq!(
            scope.route("http://127.1:8080/", true).err(),
            Some(Error::Denied)
        );
        assert!(parse("https://user:pass@site.example/").is_err());
    }

    #[test]
    fn denies_mixed_dns_and_special_use_destinations() {
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec!["https://site.example".into()],
            allow_loopback: true,
            ..Default::default()
        })
        .unwrap();
        let url = scope.route("https://site.example/", true).unwrap();
        assert!(
            scope
                .validate_addresses(&url, vec!["93.184.216.34:443".parse().unwrap()])
                .is_ok()
        );
        for unsafe_ip in [
            "127.0.0.1:443",
            "10.0.0.1:443",
            "169.254.169.254:443",
            "192.0.2.1:443",
            "100.100.100.200:443",
            "[::ffff:127.0.0.1]:443",
            "[64:ff9b::7f00:1]:443",
            "[2002:7f00:1::]:443",
            "[3fff::1]:443",
        ] {
            assert_eq!(
                scope
                    .validate_addresses(
                        &url,
                        vec![
                            "93.184.216.34:443".parse().unwrap(),
                            unsafe_ip.parse().unwrap()
                        ]
                    )
                    .err(),
                Some(Error::Denied),
                "{unsafe_ip}"
            );
        }
    }

    // Ported from tests/policy.test.ts ("private opt-in still denies metadata and
    // unrelated origins") and tests/practical-defaults.test.ts.
    #[test]
    fn private_network_grant_admits_only_private_ranges_of_granted_origins() {
        let options = BrowserOptions {
            allowed_origins: vec!["http://10.0.0.1".into(), "http://private.example".into()],
            ..Default::default()
        };
        let closed = Scope::new(&options).unwrap();
        assert_eq!(closed.route("http://10.0.0.1/", true).err(), Some(Error::Denied));
        let mut open = Scope::new(&options).unwrap();
        open.widen(true, false);
        assert!(open.route("http://10.0.0.1/", true).is_ok());
        assert_eq!(open.route("http://10.0.0.2/", true).err(), Some(Error::Denied));
        let url = open.route("http://private.example/", true).unwrap();
        for private in [
            "10.1.2.3:80",
            "172.16.0.9:80",
            "192.168.1.2:80",
            "100.64.0.1:80",
            "[fd00::1]:80",
            "[::ffff:192.168.1.2]:80",
        ] {
            assert!(
                open.validate_addresses(&url, vec![private.parse().unwrap()]).is_ok(),
                "{private}"
            );
            assert_eq!(
                closed.validate_addresses(&url, vec![private.parse().unwrap()]).err(),
                Some(Error::Denied),
                "{private}"
            );
        }
        for never in [
            "127.0.0.1:80",
            "[::1]:80",
            "[::ffff:127.0.0.1]:80",
            "169.254.169.254:80",
            "0.0.0.0:80",
            "224.0.0.1:80",
            "[fe80::1]:80",
            "[ff02::1]:80",
            "192.0.2.1:80",
        ] {
            assert_eq!(
                open.validate_addresses(&url, vec![never.parse().unwrap()]).err(),
                Some(Error::Denied),
                "{never}"
            );
        }
    }

    #[test]
    fn any_resource_origin_admits_static_reads_but_never_another_document() {
        let mut scope = Scope::new(&BrowserOptions {
            allowed_origins: vec!["https://site.example".into()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(scope.route("https://cdn.example/a.css", false).err(), Some(Error::Denied));
        scope.widen(false, true);
        let asset = scope.route("https://cdn.example/a.css", false).unwrap();
        assert!(!scope.document_origin(&asset));
        assert_eq!(scope.route("https://cdn.example/", true).err(), Some(Error::Denied));
        // The address class of a literal resource host is still checked.
        assert_eq!(scope.route("http://192.168.1.2/a.css", false).err(), Some(Error::Denied));
        assert_eq!(scope.route("http://127.0.0.1/a.css", false).err(), Some(Error::Denied));
    }

    #[test]
    fn navigation_reach_admits_redirects_and_direct_navigation_separately() {
        let options = BrowserOptions {
            allowed_origins: vec!["https://site.example".into()],
            ..Default::default()
        };
        let pinned = Scope::new(&options).unwrap();
        assert!(!pinned.crosses());
        for url in ["https://idp.example/", "https://www.site.example/"] {
            assert_eq!(pinned.route_navigation(url).err(), Some(Error::Denied));
            assert_eq!(pinned.route_redirect(url).err(), Some(Error::Denied));
        }
        // Listed origins: a redirect may lead there, a navigation the agent asks for may not.
        let mut listed = Scope::new(&options).unwrap();
        listed.admit_navigation(&["https://idp.example".into()], false, false).unwrap();
        assert!(listed.crosses());
        assert!(listed.route_redirect("https://idp.example/authorize").is_ok());
        assert_eq!(listed.route_navigation("https://idp.example/").err(), Some(Error::Denied));
        assert_eq!(listed.route_redirect("https://other.example/").err(), Some(Error::Denied));
        // Neither admission widens what the bound document may load or write to.
        assert_eq!(listed.route("https://idp.example/", true).err(), Some(Error::Denied));
        assert_eq!(listed.route("https://idp.example/a.js", false).err(), Some(Error::Denied));
        // Once the session is bound there, the origin it left can be returned to, and only that.
        let landed = listed.route_redirect("https://idp.example/authorize").unwrap();
        assert!(listed.rebind(&landed));
        assert!(!listed.rebind(&landed));
        assert!(listed.document_origin(&landed));
        assert!(listed.route("https://idp.example/a.js", false).is_ok());
        assert_eq!(listed.route("https://site.example/", true).err(), Some(Error::Denied));
        assert!(listed.route_navigation("https://site.example/again").is_ok());
        assert_eq!(listed.route_navigation("https://other.example/").err(), Some(Error::Denied));
        // The broad grant opens any origin directly; the address class still decides.
        let mut any = Scope::new(&options).unwrap();
        any.admit_navigation(&[], true, true).unwrap();
        assert!(any.route_navigation("https://other.example/").is_ok());
        for local in ["http://127.0.0.1/", "http://10.0.0.1/", "http://169.254.169.254/", "http://[::1]/"] {
            assert_eq!(any.route_navigation(local).err(), Some(Error::Denied), "{local}");
            assert_eq!(any.route_redirect(local).err(), Some(Error::Denied), "{local}");
        }
        assert!(any.route_navigation("ftp://other.example/").is_err());
        assert!(any.route_navigation("https://user@other.example/").is_err());
        assert!(any.admit_navigation(&["https://a.example/path".into()], false, false).is_err());
        assert!(any.admit_navigation(&vec!["https://a.example".to_owned(); 65], false, false).is_err());
    }
}
