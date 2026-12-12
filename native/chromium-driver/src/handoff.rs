use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::{Origin, Url};

use crate::{
    Chromium, DriverError as Error, OPERATION, Result, cdp,
    network::{self, Method},
    request_hold::WritePayload,
    scoped::{self, Active, Target},
};

const POLL: Duration = Duration::from_millis(35);
const REQUEST_LIMIT: Duration = Duration::from_secs(2);
const MAX_REQUESTS: usize = 128;
const MAX_BYTES: usize = 32 * 1024 * 1024;

pub(crate) struct Manual {
    origin: Origin,
    control: HandoffControl,
    committed: BTreeMap<(Url, String), u16>,
    requests: BTreeMap<(String, Url), String>,
    pending: BTreeMap<u64, Document>,
    remaining_requests: usize,
    remaining_bytes: usize,
}

struct Document {
    url: Url,
    loader: String,
    status: u16,
}

pub struct HandoffControl {
    until: Instant,
    cancelled: Arc<AtomicBool>,
    allowed: Box<dyn Fn() -> bool + Send + Sync>,
}

impl HandoffControl {
    pub fn new(
        until: Instant,
        cancelled: Arc<AtomicBool>,
        allowed: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        let now = Instant::now();
        if until <= now || until > now + Duration::from_secs(120) {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            until,
            cancelled,
            allowed: Box::new(allowed),
        })
    }

    fn live(&self) -> bool {
        Instant::now() < self.until && !self.cancelled.load(Ordering::Acquire) && (self.allowed)()
    }

    fn revoke(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

impl Chromium {
    /// Bind approval to the exact top-level document before trusting its UI.
    pub fn handoff_binding(&mut self, cancel: &AtomicBool) -> Result<[u8; 32]> {
        let (url, _) = self.current.clone().ok_or(Error::Stale)?;
        let origin = self.handoff_origin()?;
        if crate::scope::parse(&url)?.origin() != origin {
            return Err(Error::Denied);
        }
        let loader = self.live_dom_loader(&url, Instant::now() + OPERATION, cancel)?;
        let mut digest = Sha256::new();
        digest.update(b"adl-manual-browser-v1");
        for field in [&self.session, &self.frame, &url, &loader] {
            digest.update(field.len().to_le_bytes());
            digest.update(field.as_bytes());
        }
        Ok(digest.finalize().into())
    }

    pub fn begin_handoff(
        &mut self,
        binding: &[u8; 32],
        control: HandoffControl,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if self.handoff.is_some() || self.handoff_binding(cancel)? != *binding {
            return Err(Error::Stale);
        }
        let (current, status) = self.current.clone().ok_or(Error::Stale)?;
        let url = crate::scope::parse(&current)?;
        let origin = self.handoff_origin()?;
        self.cancel_page_write();
        self.pending_form = None;
        self.semantic_refs.clear();
        self.command(
            "Page.bringToFront",
            json!({}),
            Instant::now() + OPERATION,
            cancel,
        )?;
        let until = Instant::now() + OPERATION;
        self.command("Network.enable", json!({}), until, cancel)?;
        let loader = self.live_dom_loader(&current, until, cancel)?;
        if self.handoff_binding(cancel)? != *binding || !control.live() {
            return Err(Error::Stale);
        }
        self.handoff = Some(Manual {
            origin,
            control,
            committed: BTreeMap::from([((document_key(url), loader), status)]),
            requests: BTreeMap::new(),
            pending: BTreeMap::new(),
            remaining_requests: MAX_REQUESTS,
            remaining_bytes: MAX_BYTES,
        });
        Ok(())
    }

    pub fn pump_handoff(&mut self) -> Result<()> {
        let active = self.active.as_ref().ok_or(Error::Unsupported)?;
        let handoff = self.handoff.as_mut().ok_or(Error::Stale)?;
        let cdp = self.cdp.as_mut().ok_or(Error::Browser)?;
        let target = Target {
            session: &self.session,
            frame: &self.frame,
        };
        if !handoff.control.live() {
            return Err(Error::Cancelled);
        }
        let request = match cdp.receive(
            (Instant::now() + POLL).min(handoff.control.until),
            &handoff.control.cancelled,
        ) {
            Ok(event) => event,
            Err(Error::Timeout) => return Ok(()),
            Err(error) => return Err(error),
        };
        handoff.handle_event(
            active,
            cdp,
            target,
            &request,
            Instant::now() + REQUEST_LIMIT,
            &crate::NO_CANCEL,
        )
    }

    pub fn refresh_handoff(&mut self, cancel: &AtomicBool) -> Result<()> {
        let origin = self.handoff.as_ref().ok_or(Error::Stale)?.origin.clone();
        let until = Instant::now() + OPERATION;
        let response = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        let frame = &response["frameTree"]["frame"];
        if frame["id"] != self.frame || frame.get("unreachableUrl").is_some() {
            return Err(Error::Stale);
        }
        let raw = frame["url"].as_str().ok_or(Error::Stale)?;
        let loader = frame["loaderId"].as_str().ok_or(Error::Stale)?.to_owned();
        let url = crate::scope::parse(raw)?;
        if url.origin() != origin {
            return Err(Error::Denied);
        }
        let status = *self
            .handoff
            .as_ref()
            .ok_or(Error::Stale)?
            .committed
            .get(&(document_key(url), loader))
            .ok_or(Error::Stale)?;
        self.current = Some((raw.to_owned(), status));
        Ok(())
    }

    pub fn end_handoff(&mut self, cancel: &AtomicBool) -> Result<()> {
        let Some(manual) = &self.handoff else {
            return Ok(());
        };
        manual.control.revoke();
        if self.refresh_handoff(cancel).is_err() {
            self.close();
            self.handoff = None;
            return Err(Error::Stale);
        }
        self.abort_unstarted_handoff();
        self.active
            .as_mut()
            .ok_or(Error::Unsupported)?
            .handoff_authenticated = true;
        self.history.clear();
        self.semantic_refs.clear();
        self.pending_form = None;
        Ok(())
    }

    pub fn abort_unstarted_handoff(&mut self) {
        if let Some(manual) = self.handoff.take() {
            manual.control.revoke();
        }
        if let Some(cdp) = &mut self.cdp {
            let _ = cdp.send("Network.disable", json!({}), Some(&self.session));
        }
    }

    fn handoff_origin(&self) -> Result<Origin> {
        self.active
            .as_ref()
            .and_then(|active| active.handoff_origin.clone())
            .ok_or(Error::Unsupported)
    }
}

impl Manual {
    pub(crate) fn command(
        &mut self,
        active: &Active,
        cdp: &mut cdp::Cdp,
        target: Target<'_>,
        method: &str,
        params: Value,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let id = cdp.send(method, params, Some(target.session))?;
        loop {
            let message = cdp.receive(until, cancel)?;
            if message["id"].as_u64() == Some(id) {
                return cdp::result(message);
            }
            self.handle_event(active, cdp, target, &message, until, cancel)?;
        }
    }

    fn handle_event(
        &mut self,
        active: &Active,
        cdp: &mut cdp::Cdp,
        target: Target<'_>,
        event: &Value,
        until: Instant,
        caller: &AtomicBool,
    ) -> Result<()> {
        if let Some(id) = event["id"].as_u64()
            && let Some(document) = self.pending.remove(&id)
            && cdp::result(event.clone()).is_ok()
        {
            self.committed
                .insert((document.url, document.loader), document.status);
        }
        let params = &event["params"];
        if event["method"] == "Network.requestWillBeSent"
            && event["sessionId"] == target.session
            && params["frameId"] == target.frame
            && params["type"] == "Document"
            && let (Some(id), Some(loader), Some(raw)) = (
                params["requestId"].as_str(),
                params["loaderId"].as_str(),
                params["request"]["url"].as_str(),
            )
            && let Ok(url) = active.scope.route(raw, true)
            && url.origin() == self.origin
            && id.len() <= 128
            && loader.len() <= 128
            && self.requests.len() < 2 * MAX_REQUESTS
        {
            self.requests
                .insert((id.to_owned(), document_key(url)), loader.to_owned());
        }
        if event["method"] == "Fetch.requestPaused"
            && self.serve(active, cdp, target, event, until, caller).is_err()
        {
            cdp.deny(event)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn serve(
        &mut self,
        active: &Active,
        cdp: &mut cdp::Cdp,
        target: Target<'_>,
        event: &Value,
        until: Instant,
        caller: &AtomicBool,
    ) -> Result<()> {
        let until = until
            .min(self.control.until)
            .min(Instant::now() + REQUEST_LIMIT);
        let allowed = || !caller.load(Ordering::Acquire) && self.control.live();
        let params = &event["params"];
        if event["sessionId"] != target.session
            || params["frameId"] != target.frame
            || !allowed()
            || self.remaining_requests == 0
            || self.remaining_bytes == 0
        {
            return Err(Error::Denied);
        }
        let request = &params["request"];
        if crate::form::cookie_update::is_probe(request) {
            return Err(Error::Denied);
        }
        let document = params["resourceType"] == "Document";
        let destination = active
            .scope
            .route(request["url"].as_str().ok_or(Error::Denied)?, document)?;
        if destination.origin() != self.origin {
            return Err(Error::Denied);
        }
        let id = params["requestId"].as_str().ok_or(Error::Browser)?;
        let navigation = if document {
            let network_id = params["networkId"].as_str().ok_or(Error::Stale)?;
            let key = document_key(destination.clone());
            let loader = self
                .requests
                .remove(&(network_id.to_owned(), key.clone()))
                .ok_or(Error::Stale)?;
            Some((key, loader))
        } else {
            None
        };
        let payload;
        let method = match request["method"].as_str() {
            Some("GET") => Method::Get,
            Some("HEAD") if !document => Method::Head,
            Some("OPTIONS") if !document => Method::Options,
            _ => {
                payload = WritePayload::from_cdp(request).ok_or(Error::Denied)?;
                payload.method()
            }
        };
        self.remaining_requests -= 1;
        let before_send = || {
            if allowed() {
                Ok(())
            } else {
                Err(Error::Cancelled)
            }
        };
        let response = if document {
            network::fetch_manual_document(
                &active.scope,
                &destination,
                method,
                &request["headers"],
                &self.origin,
                self.remaining_bytes,
                until,
                &self.control.cancelled,
                before_send,
            )
        } else {
            network::fetch_in_browser_session(
                &active.scope,
                &destination,
                method,
                Some(&request["headers"]),
                &self.origin,
                Some(self.remaining_bytes),
                until,
                &self.control.cancelled,
                before_send,
            )
        };
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                // A write transport error may hide a response body overrun.
                // It is safer to exhaust the permit than to repeat an uncertain write.
                self.remaining_bytes = 0;
                return Err(error);
            }
        };
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(response.body.len())
            .ok_or(Error::Limit)?;
        let redirect = scoped::redirect(&active.scope, &destination, &response, document)?;
        if redirect
            .as_ref()
            .is_some_and(|url| url.origin() != self.origin)
            || !allowed()
        {
            return Err(Error::Denied);
        }
        if document
            && redirect.is_none()
            && !matches!(response.status, 204 | 205)
            && !response
                .header("content-type")
                .and_then(|value| value.split(';').next())
                .is_some_and(|mime| matches!(mime.trim(), "text/html" | "text/plain"))
        {
            return Err(Error::Unsupported);
        }
        let headers =
            scoped::renderer_headers_with_handoff(&response, document, active.javascript, true);
        let sent = cdp.send(
            "Fetch.fulfillRequest",
            json!({"requestId":id,"responseCode":response.status,
            "responseHeaders":headers,"body":STANDARD.encode(&response.body)}),
            Some(target.session),
        )?;
        if let Some((url, loader)) = navigation
            && redirect.is_none()
            && !matches!(response.status, 204 | 205)
        {
            self.pending.insert(
                sent,
                Document {
                    url,
                    loader,
                    status: response.status,
                },
            );
        }
        Ok(())
    }
}

fn document_key(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}
