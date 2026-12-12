use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};
use url::{Origin, Url};

use crate::cdp::{self, Cdp};
use crate::drag::Interception;
use crate::http::Response;
use crate::network::{self, Method};
use crate::request_hold::{self, Window};
use crate::scope::Scope;
use crate::{DriverError as Error, Result, check};

#[path = "history.rs"]
pub(crate) mod history;
#[path = "link_click.rs"]
mod link_click;

const MAX_REQUESTS: usize = 128;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const RESOURCE_LIMIT: Duration = Duration::from_secs(3);
const SETTLE_QUIET: Duration = Duration::from_millis(125);
const SETTLE_LIMIT: Duration = Duration::from_millis(500);
const KEY_LINK_SETTLE_LIMIT: Duration = Duration::from_secs(4);

pub(crate) struct Active {
    pub scope: Scope,
    pub(crate) handoff_origin: Option<Origin>,
    pub(crate) handoff_authenticated: bool,
    pub javascript: bool,
    pub(crate) trusted_click: bool,
    pub(crate) trusted_drag: bool,
    pub(crate) compatibility_input: bool,
    /// Hover and key input without an origin-bound privilege (see `guarded_input`).
    pub(crate) guarded_input: bool,
    resource_reads_blocked: bool,
    pub(crate) drag: Interception,
    pub(crate) write: Option<Window>,
    /// How the next DOM interaction treats what the page sends (see `action_hold`).
    pub(crate) hold: crate::action_hold::Plan,
    link: Option<link_click::PendingLink>,
    requests: usize,
    bytes: usize,
    /// After this instant a navigation stops fetching subresources (the page keeps loading without them).
    subresources_until: Option<Instant>,
    /// What this session's mediator refused, as the agent is told about it.
    pub(crate) ledger: crate::warnings::Ledger,
    /// A navigation moved the session to another origin and nobody was told yet (see `cross_origin`).
    pub(crate) origin_changed: bool,
}

struct Navigation<'grant> {
    expected: Option<Url>,
    redirect_origin: Option<Origin>,
    redirects: usize,
    served: Option<(Url, u16)>,
    acknowledgements: BTreeSet<u64>,
    exact: bool,
    before_send: Option<&'grant dyn Fn() -> Result<()>>,
    /// A final 204/205 answer ends the request and leaves the document in place (otherwise it fails
    /// the navigation).
    keeps_document: bool,
    /// The final answer was 204/205 and the request was ended.
    no_content: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Target<'ids> {
    pub session: &'ids str,
    pub frame: &'ids str,
}

impl Active {
    pub(crate) fn new(scope: Scope, javascript: bool) -> Self {
        Self {
            scope,
            handoff_origin: None,
            handoff_authenticated: false,
            javascript,
            trusted_click: false,
            trusted_drag: false,
            compatibility_input: false,
            guarded_input: false,
            resource_reads_blocked: false,
            drag: Interception::default(),
            write: None,
            hold: crate::action_hold::Plan::for_new_session(),
            link: None,
            requests: 0,
            subresources_until: None,
            bytes: 0,
            ledger: crate::warnings::Ledger::default(),
            origin_changed: false,
        }
    }

    /// Moves the binding of the session to the origin of `url`, the document a navigation is about
    /// to commit (see `cross_origin` for the rules). Everything that belonged to the origin it
    /// leaves ends here, before the new document exists: a held write is given up, containment and
    /// the form target are forgotten and the browser's cookie jar is emptied. A session that was
    /// launched with origin-bound privileges has no reach and never gets here; it is refused anyway.
    pub(crate) fn leave_origin(&mut self, cdp: &mut Cdp, target: Target<'_>, url: &Url) -> Result<()> {
        if self.scope.document_origin(url) {
            return Ok(());
        }
        if self.handoff_origin.is_some()
            || self.trusted_click
            || self.trusted_drag
            || self.compatibility_input
            || !self.scope.in_reach(url)
        {
            return Err(Error::Denied);
        }
        self.cancel_page_write(cdp, target)?;
        self.hold.end_containment();
        cdp.send("Network.clearBrowserCookies", json!({}), Some(target.session))?;
        self.scope.rebind(url);
        self.origin_changed = true;
        Ok(())
    }

    /// Fails a paused request and records, origin-only, why it was refused.
    fn refuse(&mut self, cdp: &mut Cdp, event: &Value, code: &'static str) -> Result<()> {
        self.note(event, code);
        cdp.deny(event)
    }

    fn note(&mut self, event: &Value, code: &'static str) {
        let params = &event["params"];
        let request = &params["request"];
        self.ledger.record(
            code,
            request["url"].as_str(),
            crate::warnings::resource_type(params["resourceType"].as_str().unwrap_or("")),
            crate::warnings::method(request["method"].as_str().unwrap_or("")),
        );
    }

    /// A refused write is `method_requires_approval` while an action runs and a background write otherwise.
    fn write_code(&self) -> &'static str {
        if self.ledger.window_open() {
            crate::warnings::METHOD_REQUIRES_APPROVAL
        } else {
            crate::warnings::BACKGROUND_WRITE_BLOCKED
        }
    }

    pub(crate) fn block_resource_reads(&mut self) {
        self.resource_reads_blocked = true;
    }

    pub(crate) fn replace_resource_read_block(&mut self, blocked: bool) -> bool {
        std::mem::replace(&mut self.resource_reads_blocked, blocked)
    }

    pub(crate) fn navigate(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        url: Url,
        redirect_origin: Option<Origin>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<(String, u16, String)>> {
        check(until, cancel)?;
        self.cancel_page_write(cdp, target)?;
        self.hold.end_containment();
        // An answer without content (HTTP 204/205) keeps the document, and with it what it had not
        // reported yet; a navigation that commits replaces it.
        let unreported = self.ledger.suspend_document();
        self.requests = 0;
        self.bytes = 0;
        let call = cdp.send(
            "Page.navigate",
            json!({"url":url.as_str(), "frameId":target.frame}),
            Some(target.session),
        )?;
        let mut navigation = Navigation {
            expected: Some(url),
            redirect_origin,
            redirects: 0,
            served: None,
            acknowledgements: BTreeSet::new(),
            exact: false,
            before_send: None,
            keeps_document: true,
            no_content: false,
        };
        let mut loader = None;
        let mut loaded = BTreeSet::new();
        let mut replied = false;
        loop {
            let message = cdp.receive(until, cancel)?;
            let id = message["id"].as_u64();
            if id == Some(call) {
                let reply = cdp::result(message)?;
                replied = true;
                if navigation.no_content {
                    // The request was ended here; the browser reports the abort and keeps its page.
                } else if reply.get("errorText").is_some() || reply["isDownload"] == true {
                    return Err(Error::Denied);
                } else {
                    loader = Some(reply["loaderId"].as_str().ok_or(Error::Stale)?.to_owned());
                }
            } else if id.is_some_and(|id| navigation.acknowledgements.remove(&id)) {
                cdp::result(message)?;
            } else if message["method"] == "Fetch.requestPaused" {
                self.serve(cdp, target, &message, Some(&mut navigation), until, cancel)?;
            } else if message["method"] == "Page.lifecycleEvent"
                && message["sessionId"] == target.session
                && message["params"]["name"] == "load"
                && message["params"]["frameId"] == target.frame
            {
                if loaded.len() >= 16 {
                    return Err(Error::Limit);
                }
                loaded.insert(
                    message["params"]["loaderId"]
                        .as_str()
                        .ok_or(Error::Browser)?
                        .to_owned(),
                );
            }
            if navigation.no_content && replied && navigation.acknowledgements.is_empty() {
                self.ledger.restore_document(unreported);
                self.ledger.notice(crate::warnings::NO_CONTENT, crate::warnings::NO_CONTENT_NOTICE);
                return Ok(None);
            }
            if navigation.acknowledgements.is_empty()
                && let Some(loader) = loader.as_ref().filter(|id| loaded.contains(*id))
                && let Some((url, status)) = navigation.served.take()
            {
                return Ok(Some((url.to_string(), status, loader.clone())));
            }
        }
    }

    pub(crate) fn command(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        method: &str,
        params: Value,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        check(until, cancel)?;
        let id = cdp.send(method, params, Some(target.session))?;
        loop {
            let mut message = cdp.receive(until, cancel)?;
            if message["id"].as_u64() == Some(id) {
                return cdp::result(message);
            }
            self.observe_page_requests(cdp, target, &message)?;
            self.drag.record(&mut message, target.session)?;
            if message["method"] == "Fetch.requestPaused" {
                self.serve(cdp, target, &message, None, until, cancel)?;
            }
        }
    }

    pub(crate) fn settle(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let start = Instant::now();
        let mut idle = (start + SETTLE_QUIET).min(until);
        loop {
            let limit = if self
                .link
                .as_ref()
                .is_some_and(|link| link.is_attested_keyboard_navigation())
            {
                KEY_LINK_SETTLE_LIMIT
            } else {
                SETTLE_LIMIT
            };
            let end = (start + limit).min(until);
            // Network and Fetch may both arrive after dispatch has returned.
            // Give the action's bounded correlation window time to collect both.
            let receive_until = if self.write.as_ref().is_some_and(Window::is_draining)
                || self.link.as_ref().is_some_and(|link| link.is_draining())
            {
                end
            } else {
                idle.min(end)
            };
            match cdp.receive(receive_until, cancel) {
                Ok(message) => {
                    self.observe_page_requests(cdp, target, &message)?;
                    if message["method"] == "Fetch.requestPaused" {
                        self.serve(cdp, target, &message, None, until, cancel)?;
                        idle = (Instant::now() + SETTLE_QUIET).min(until);
                    }
                }
                Err(Error::Timeout) => return check(until, cancel),
                Err(error) => return Err(error),
            }
        }
    }

    fn observe_page_requests(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        event: &Value,
    ) -> Result<()> {
        self.hold.observe_navigation(event, target);
        if let Some(link) = self.link.as_mut() {
            link.observe(event, target);
        }
        if self
            .write
            .as_ref()
            .is_some_and(|watch| Instant::now() >= watch.deadline)
        {
            self.cancel_page_write(cdp, target)?;
        }
        if let Some(watch) = self.write.as_mut() {
            let denied = watch.record(event, target);
            let document = (!denied.is_empty()).then(|| watch.document.as_str().to_owned());
            for id in denied {
                // A write that was already held is refused too (a second write, or the page moved on).
                self.ledger.record(
                    crate::warnings::REQUEST_NOT_APPROVABLE,
                    document.as_deref(),
                    "other",
                    "other",
                );
                cdp.deny_request(target.session, &id)?;
            }
        }
        Ok(())
    }

    pub(crate) fn serve_background(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        event: &Value,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.observe_page_requests(cdp, target, event)?;
        if event["method"] == "Fetch.requestPaused" {
            self.serve(cdp, target, event, None, until, cancel)?;
        }
        Ok(())
    }

    pub(crate) fn cancel_page_write(&mut self, cdp: &mut Cdp, target: Target<'_>) -> Result<()> {
        let Some(mut watch) = self.write.take() else {
            return Ok(());
        };
        for id in watch.cancel() {
            cdp.deny_request(target.session, &id)?;
        }
        cdp.send("Network.disable", json!({}), Some(target.session))?;
        cdp.send("Runtime.disable", json!({}), Some(target.session))?;
        Ok(())
    }

    fn serve(
        &mut self,
        cdp: &mut Cdp,
        target: Target<'_>,
        event: &Value,
        navigation: Option<&mut Navigation<'_>>,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let params = &event["params"];
        let request = &params["request"];
        if crate::form::cookie_update::is_probe(request) {
            return cdp.deny(event);
        }
        // A frame of the page's own renderer: a scripted session lets its documents load through
        // this same function (route, origin, size and content rules), because the page's policy
        // limits frames to its own origin (`frame-src 'self'`).
        let child_frame = crate::frame_policy::child_frame(
            self.javascript && self.handoff_origin.is_none(),
            event["sessionId"] == target.session,
            params["frameId"] != target.frame,
        );
        let mut navigation = navigation;
        if child_frame && params["resourceType"] == "Document" {
            navigation = None;
        }
        if let Some(watch) = self.write.as_mut() {
            match watch.intercept(event, target, &self.scope) {
                request_hold::Interception::Park => return Ok(()),
                request_hold::Interception::Refuse(abandoned) => {
                    let code = watch.refusal();
                    let document = watch.document.as_str().to_owned();
                    for id in abandoned {
                        self.ledger.record(code, Some(&document), "other", "other");
                        cdp.deny_request(target.session, &id)?;
                    }
                    return self.refuse(cdp, event, code);
                }
                request_hold::Interception::Ignore => {}
            }
        }
        let kind = params["resourceType"].as_str().unwrap_or("");
        let document = kind == "Document";
        if document
            && self.hold.form_attempts()
            && navigation.is_none()
            && event["sessionId"] == target.session
            && params["frameId"] == target.frame
            && request["method"].as_str() == Some("GET")
            && self.hold.expects_form_get()
        {
            // A GET form submission of the interaction that is being captured is a navigation, not a
            // write: it never proceeds in the page, and the caller may run it as a navigation.
            let accepted = match self.write.as_ref() {
                Some(watch) if watch.collecting() => {
                    self.hold.accept_form_get(request["url"].as_str(), &self.scope, &watch.document)
                }
                _ => false,
            };
            if !accepted {
                self.note(event, crate::warnings::REQUEST_NOT_APPROVABLE);
            }
            return crate::action_hold::abort(cdp, event);
        }
        if document
            && self.hold.form_attempts()
            && navigation.is_none()
            && event["sessionId"] == target.session
            && params["frameId"] == target.frame
            && !matches!(request["method"].as_str(), Some("GET" | "HEAD") | None)
        {
            // A form submission of the page. Its navigation never proceeds and the document stays;
            // the bytes are kept only as the one write of the interaction that is being captured.
            let captured = match self.write.as_mut() {
                Some(watch) => watch.capture_submission(event, &self.scope, self.hold.form_target()),
                None => Err((self.write_code(), Vec::new())),
            };
            if let Err((code, abandoned)) = captured {
                for id in abandoned {
                    cdp.deny_request(target.session, &id)?;
                }
                self.note(event, code);
            }
            return crate::action_hold::abort(cdp, event);
        }
        if !child_frame && (event["sessionId"] != target.session || params["frameId"] != target.frame) {
            // A document in a child frame (an embed, an ad) is background traffic, not a navigation of the page.
            if document {
                self.ledger.record(
                    crate::warnings::REQUEST_DENIED,
                    request["url"].as_str(),
                    "subframe",
                    crate::warnings::method(request["method"].as_str().unwrap_or("")),
                );
                return cdp.deny(event);
            }
            return self.refuse(cdp, event, crate::warnings::REQUEST_DENIED);
        }
        if document && !child_frame && let Some(link) = self.link.as_mut() {
            return if link.park(event) {
                Ok(())
            } else {
                self.refuse(cdp, event, crate::warnings::REQUEST_DENIED)
            };
        }
        if document && navigation.is_none() && self.hold.contained() {
            // A contained control tried to leave the page: the attempt ends and the document stays.
            self.note(event, crate::warnings::CONTAINED_REQUEST_BLOCKED);
            return crate::action_hold::abort(cdp, event);
        }
        if !document && self.resource_reads_blocked {
            // New reads are closed after an interaction; a write is reported as the write it is.
            let code = if matches!(request["method"].as_str(), Some("GET" | "HEAD")) {
                crate::warnings::CONTAINED_REQUEST_BLOCKED
            } else {
                self.write_code()
            };
            return self.refuse(cdp, event, code);
        }
        let Some(raw) = request["url"].as_str() else {
            return self.refuse(cdp, event, crate::warnings::REQUEST_DENIED);
        };
        let mut navigation = navigation.filter(|_| document);
        // A hop of a navigation may be on another origin of the session's reach; which hop is
        // expected was decided when it was admitted, and is checked below.
        let route = if navigation.is_some() {
            self.scope.route_redirect(raw)
        } else {
            self.scope.route(raw, document)
        };
        let url = match route {
            Ok(url) => url,
            Err(error) => {
                let code = if error == Error::Denied && crate::warnings::origin_of(raw).is_some() {
                    crate::warnings::ORIGIN_NOT_ALLOWED
                } else {
                    crate::warnings::REQUEST_DENIED
                };
                self.refuse(cdp, event, code)?;
                return if navigation.is_some() {
                    Err(error)
                } else {
                    Ok(())
                };
            }
        };
        if document
            && !child_frame
            && navigation.as_ref().and_then(|nav| nav.expected.as_ref()) != Some(&url)
        {
            return self.refuse(cdp, event, crate::warnings::REQUEST_DENIED);
        }
        // A grant for static assets is not permission to fetch arbitrary APIs.
        if !document
            && !self.scope.document_origin(&url)
            && !matches!(
                kind,
                "Stylesheet" | "Image" | "Media" | "Font" | "Script" | "Manifest"
            )
        {
            return self.refuse(cdp, event, crate::warnings::ORIGIN_NOT_ALLOWED);
        }
        let method = match request["method"].as_str() {
            Some("GET") => Method::Get,
            Some("HEAD") if !document => Method::Head,
            Some("HEAD") | None => {
                return self.refuse(cdp, event, crate::warnings::REQUEST_DENIED);
            }
            _ => {
                let code = self.write_code();
                return self.refuse(cdp, event, code);
            }
        };
        if self.requests >= MAX_REQUESTS {
            // Only the document itself is a hard failure; a page with many subresources keeps
            // loading with the surplus ones blocked (reported as response_blocked).
            self.refuse(cdp, event, crate::warnings::RESPONSE_BLOCKED)?;
            return if document { Err(Error::Limit) } else { Ok(()) };
        }
        if self.requests == 0 {
            // A page with hundreds of subresources must not use the whole action timeout on them:
            // the rest are blocked once 70% of it is spent, leaving room for load and observation.
            let now = Instant::now();
            self.subresources_until = Some(now + until.saturating_duration_since(now).mul_f64(0.7));
        } else if !document && self.subresources_until.is_some_and(|end| Instant::now() >= end) {
            return self.refuse(cdp, event, crate::warnings::RESPONSE_BLOCKED);
        }
        self.requests += 1;
        crate::warnings::clear_cause();
        let request_deadline = if document {
            until
        } else {
            (Instant::now() + RESOURCE_LIMIT).min(until)
        };
        let headers = Some(&request["headers"]);
        let shared = self.handoff_origin.as_ref().filter(|origin| **origin == url.origin());
        let on_handoff_origin = shared.is_some();
        let guard = navigation.as_ref().and_then(|nav| nav.before_send);
        let response = if let Some(origin) = shared.filter(|_| self.handoff_authenticated) {
            network::fetch_in_browser_session(
                &self.scope, &url, method, headers, origin, None, request_deadline, cancel,
                || guard.map_or(Ok(()), |guard| guard()),
            )
        } else if let Some(guard) = guard {
            network::fetch_with_guard(
                &self.scope,
                &url,
                method,
                headers,
                request_deadline,
                cancel,
                guard,
            )
        } else {
            network::fetch(&self.scope, &url, method, headers, request_deadline, cancel)
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                // The network layer says why, when it knows (TLS, proxy, transport); a document
                // navigation passes that on as the failure's reason.
                let cause = crate::warnings::take_cause();
                let code = match (error, cause) {
                    (_, Some(cause)) => cause,
                    (Error::Limit | Error::Unsupported, None) => crate::warnings::RESPONSE_BLOCKED,
                    (Error::Transport, None) => crate::warnings::TRANSPORT_FAILURE,
                    _ => crate::warnings::NETWORK_ERROR,
                };
                if document && !matches!(error, Error::Cancelled | Error::Timeout) {
                    if let Some(reason) = cause.or((error == Error::Transport).then_some(code)) {
                        crate::warnings::set_reason(reason);
                    }
                }
                self.refuse(cdp, event, code)?;
                check(until, cancel)?;
                return if document { Err(error) } else { Ok(()) };
            }
        };
        if self.bytes + response.body.len() > MAX_BYTES {
            self.refuse(cdp, event, crate::warnings::RESPONSE_BLOCKED)?;
            return if document { Err(Error::Limit) } else { Ok(()) };
        }
        self.bytes += response.body.len();
        let next = if navigation.is_some() {
            redirect_with(&url, &response, |next| self.scope.route_redirect(next))
        } else {
            redirect(&self.scope, &url, &response, document)
        };
        let next = match next {
            Ok(next) => next,
            Err(error) => {
                let code = if error == Error::Denied {
                    crate::warnings::REDIRECT_ORIGIN_NOT_ALLOWED
                } else {
                    crate::warnings::RESPONSE_BLOCKED
                };
                if let Some(refused) = location(&url, &response)
                    .filter(|_| navigation.is_some() && error == Error::Denied)
                {
                    // The refused destination (its origin only) is what the agent can act on.
                    self.ledger.record(code, Some(refused.as_str()), "document", "GET");
                    crate::cross_origin::note_refused_redirect(refused.as_str());
                    cdp.deny(event)?;
                    return Err(error);
                }
                self.refuse(cdp, event, code)?;
                return if document { Err(error) } else { Ok(()) };
            }
        };
        if child_frame
            && document
            && next.is_none()
            && !crate::frame_policy::frame_content_allowed(response.header("content-type"))
        {
            self.refuse(cdp, event, crate::warnings::RESPONSE_BLOCKED)?;
            return Ok(());
        }
        if let Some(nav) = &mut navigation {
            if next.as_ref().is_some_and(|url| {
                nav.exact
                    || nav
                        .redirect_origin
                        .as_ref()
                        .is_some_and(|origin| &url.origin() != origin && !self.scope.in_reach(url))
            }) {
                // The refused destination, not the page that redirected, is the origin worth naming.
                self.ledger.record(
                    crate::warnings::REDIRECT_ORIGIN_NOT_ALLOWED,
                    next.as_ref().map(Url::as_str),
                    "document",
                    "GET",
                );
                if let Some(next) = &next {
                    crate::cross_origin::note_refused_redirect(next.as_str());
                }
                cdp.deny(event)?;
                return Err(Error::Denied);
            }
            nav.expected = next;
            if nav.expected.is_some() {
                nav.redirects += 1;
                if nav.redirects > MAX_REDIRECTS {
                    self.refuse(cdp, event, crate::warnings::RESPONSE_BLOCKED)?;
                    return Err(Error::Limit);
                }
            } else {
                if matches!(response.status, 204 | 205) {
                    if nav.keeps_document {
                        // There is nothing to load: the request ends, the browser keeps the current
                        // document, and the caller reports a notice instead of a failure.
                        nav.no_content = true;
                        return crate::action_hold::abort(cdp, event);
                    }
                    // A navigation that cannot keep its document fails like any other.
                    crate::warnings::set_reason(crate::warnings::NO_CONTENT);
                    cdp.deny(event)?;
                    return Err(Error::Unsupported);
                }
                let content = response
                    .header("content-type")
                    .and_then(|value| value.split(';').next())
                    .map(str::trim);
                if !content.is_some_and(|ty| {
                    ["text/html", "text/plain"]
                        .iter()
                        .any(|kind| ty.eq_ignore_ascii_case(kind))
                }) {
                    self.refuse(cdp, event, crate::warnings::RESPONSE_BLOCKED)?;
                    return Err(Error::Unsupported);
                }
                // The document that is about to commit is on another origin: the session is bound
                // to it before Chromium sees a byte of it, so nothing of the new document is ever
                // judged by the origin it left.
                if let Err(error) = self.leave_origin(cdp, target, &url) {
                    self.refuse(cdp, event, crate::warnings::ORIGIN_NOT_ALLOWED)?;
                    return Err(error);
                }
                nav.served = Some((url, response.status));
            }
        }
        let request_id = params["requestId"].as_str().ok_or(Error::Browser)?;
        let mut headers = renderer_headers_with_handoff(&response, document, self.javascript, on_handoff_origin);
        if document && self.hold.form_attempts() {
            crate::action_hold::allow_form_attempts(&mut headers);
        }
        let body = base64::engine::general_purpose::STANDARD.encode(&response.body);
        let id = cdp.send("Fetch.fulfillRequest", json!({ "requestId": request_id, "responseCode": response.status, "responseHeaders": headers, "body": body }), Some(target.session))?;
        if let Some(nav) = navigation {
            nav.acknowledgements.insert(id);
        }
        Ok(())
    }
}

pub(crate) fn redirect(
    scope: &Scope,
    current: &Url,
    response: &Response,
    document: bool,
) -> Result<Option<Url>> {
    redirect_with(current, response, |next| scope.route(next, document))
}

/// Where a redirect answer points, if it can be told; only its origin is ever reported.
fn location(current: &Url, response: &Response) -> Option<Url> {
    let mut headers = response.headers.iter().filter(|(name, _)| name == "location");
    let (_, raw) = headers.next()?;
    if !(300..400).contains(&response.status) || headers.next().is_some() {
        return None;
    }
    current.join(raw).ok().filter(|url| matches!(url.scheme(), "http" | "https"))
}

/// The next hop of a redirect answer, admitted by `route` (the scope's rule for this request).
pub(crate) fn redirect_with(
    current: &Url,
    response: &Response,
    route: impl Fn(&str) -> Result<Url>,
) -> Result<Option<Url>> {
    if !(300..400).contains(&response.status) {
        return Ok(None);
    }
    if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return Err(Error::Unsupported);
    }
    let mut headers = response
        .headers
        .iter()
        .filter(|(name, _)| name == "location");
    let (_, raw) = headers.next().ok_or(Error::Denied)?;
    if headers.next().is_some() || raw.contains('\\') || raw.chars().any(char::is_control) {
        return Err(Error::Denied);
    }
    let next = if let Some(host_and_path) = raw.strip_prefix("//") {
        route(&format!("{}://{host_and_path}", current.scheme()))?
    } else if Url::parse(raw).is_ok() {
        route(raw)?
    } else {
        current.join(raw).map_err(|_| Error::Denied)?
    };
    if current.scheme() == "https" && next.scheme() != "https" {
        return Err(Error::Denied);
    }
    route(next.as_str()).map(Some)
}

pub(crate) fn renderer_headers_with_handoff(
    response: &Response,
    document: bool,
    javascript: bool,
    handoff_origin: bool,
) -> Vec<Value> {
    let mut headers: Vec<_> = response
        .headers
        .iter()
        .filter(|(name, _)| {
            (handoff_origin && name == "set-cookie") || matches!(
                name.as_str(),
                "content-type"
                    | "content-security-policy"
                    | "location"
                    | "x-frame-options"
                    | "permissions-policy"
                    | "access-control-allow-origin"
                    | "access-control-expose-headers"
                    | "cross-origin-resource-policy"
                    | "cross-origin-opener-policy"
                    | "cross-origin-embedder-policy"
                    | "x-content-type-options"
            )
        })
        .map(|(name, value)| json!({"name":name,"value":value}))
        .collect();
    headers.push(json!({"name":"Cache-Control","value":"no-store"}));
    if document {
        let sandbox = if javascript && handoff_origin {
            "sandbox allow-scripts allow-same-origin allow-forms"
        } else if javascript {
            "sandbox allow-scripts allow-same-origin"
        } else {
            "sandbox; script-src 'none'"
        };
        let forms = if javascript && handoff_origin { "'self'" } else { "'none'" };
        let frames = crate::frame_policy::frame_sources(javascript, handoff_origin);
        headers.push(json!({"name":"Content-Security-Policy", "value": format!("{sandbox}; frame-src {frames}; object-src 'none'; worker-src 'none'; form-action {forms}")}));
        headers.push(json!({"name":"Referrer-Policy","value":"no-referrer"}));
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BrowserOptions;

    #[test]
    fn redirects_revalidate_authority_and_never_downgrade_tls() {
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![
                "https://one.example".into(),
                "http://one.example".into(),
                "http://127.0.0.1".into(),
            ],
            resource_origins: vec!["https://assets.example".into()],
            allow_loopback: true,
            javascript: true,
        })
        .unwrap();
        let response = |location: &str| Response {
            status: 302,
            headers: vec![("location".into(), location.into())],
            body: Vec::new(),
        };
        let secure = scope.route("https://one.example/start", true).unwrap();
        let plain = scope.route("http://one.example/start", true).unwrap();
        assert_eq!(
            redirect(&scope, &secure, &response("/next"), true)
                .unwrap()
                .unwrap()
                .as_str(),
            "https://one.example/next"
        );
        for destination in [
            "http://one.example/next",
            "https://disallowed.example/next",
            "//assets.example/next",
        ] {
            assert_eq!(
                redirect(&scope, &secure, &response(destination), true),
                Err(Error::Denied)
            );
        }
        for destination in ["http://127.1/next", "//2130706433/next"] {
            assert_eq!(
                redirect(&scope, &plain, &response(destination), true),
                Err(Error::Denied)
            );
        }
        assert_eq!(
            redirect(&scope, &secure, &response("//assets.example/next"), false)
                .unwrap()
                .unwrap()
                .as_str(),
            "https://assets.example/next"
        );
    }

    #[test]
    fn navigation_redirects_follow_the_reach_and_never_downgrade_tls() {
        let mut scope = Scope::new(&BrowserOptions {
            allowed_origins: vec!["https://example.com".into()],
            ..Default::default()
        })
        .unwrap();
        let response = |location: &str| Response {
            status: 302,
            headers: vec![("location".into(), location.into())],
            body: Vec::new(),
        };
        let apex = scope.route("https://example.com/start", true).unwrap();
        let hop = |scope: &Scope, to: &str| {
            redirect_with(&apex, &response(to), |next| scope.route_redirect(next))
        };
        // Pinned to its origin: the apex-to-www redirect is refused, and named by origin only.
        assert_eq!(hop(&scope, "https://www.example.com/start?token=secret"), Err(Error::Denied));
        assert_eq!(
            crate::warnings::origin_of(
                location(&apex, &response("https://www.example.com/start?token=secret")).unwrap().as_str()
            )
            .as_deref(),
            Some("https://www.example.com")
        );
        scope.admit_navigation(&["https://www.example.com".into()], false, false).unwrap();
        assert_eq!(
            hop(&scope, "https://www.example.com/start").unwrap().unwrap().as_str(),
            "https://www.example.com/start"
        );
        assert_eq!(
            hop(&scope, "//www.example.com/next").unwrap().unwrap().as_str(),
            "https://www.example.com/next"
        );
        for refused in [
            "http://www.example.com/start",
            "https://other.example/",
            "https://user@www.example.com/",
            "https://127.0.0.1/",
            "ftp://www.example.com/",
        ] {
            assert!(hop(&scope, refused).is_err(), "{refused}");
        }
        // Subresources and writes of the bound document never use the navigation reach.
        assert_eq!(
            redirect(&scope, &apex, &response("https://www.example.com/app.js"), false),
            Err(Error::Denied)
        );
    }
}
