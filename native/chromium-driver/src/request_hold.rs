use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::scope::Scope;
use crate::scoped::Target;
use crate::{Chromium, DriverError as Error, OPERATION, Result, network, scoped};

pub(crate) const MAX_BODY: usize = 64 * 1024;
const MAX_CORRELATIONS: usize = 16;
const HOLD_TIME: Duration = Duration::from_secs(60);

/// Identifies a paused browser write. Only trusted Rust callers should inspect its body.
pub struct PageWritePreview {
    pub destination: Url,
    pub body_bytes: usize,
    pub binding: [u8; 32],
    pub deadline: Instant,
    payload: WritePayload,
}

impl PageWritePreview {
    pub fn body(&self) -> &[u8] {
        &self.payload.body
    }

    pub fn method(&self) -> &'static str {
        self.payload.method
    }

    pub fn content_type(&self) -> Option<&str> {
        self.payload.content_type.as_deref()
    }

    pub fn media(&self) -> Option<network::WriteMedia> {
        self.payload.media
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WritePayload {
    method: &'static str,
    content_type: Option<String>,
    media: Option<network::WriteMedia>,
    body: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct HeldWrite {
    pub fetch_id: String,
    network_id: String,
    pub destination: Url,
    pub headers: Value,
    payload: WritePayload,
    binding: [u8; 32],
    /// A form submission: the browser's own navigation was aborted when its bytes were kept, so
    /// there is no paused request to answer or to give up.
    detached: bool,
}

#[derive(PartialEq)]
enum Phase {
    Idle,
    Recording,
    Draining,
    Held,
    Sending,
}

enum RequestProof {
    Action(Option<(Url, WritePayload)>),
    Unrelated,
}

enum Correlation {
    Request(RequestProof),
    Pause(HeldWrite),
    RejectedPause,
}

pub(crate) struct Window {
    pub document: Url,
    pub loader: String,
    pub deadline: Instant,
    script_id: String,
    phase: Phase,
    correlations: BTreeMap<String, Correlation>,
    held: Option<HeldWrite>,
    /// Why the latest `Interception::Refuse` refused (a `warnings` code).
    refusal: &'static str,
}

pub(crate) enum Interception {
    Ignore,
    Park,
    Refuse(Vec<String>),
}

impl Window {
    pub(crate) fn new(document: Url, loader: String, script_id: String) -> Self {
        Self {
            document,
            loader,
            deadline: Instant::now() + HOLD_TIME,
            script_id,
            phase: Phase::Idle,
            correlations: BTreeMap::new(),
            held: None,
            refusal: crate::warnings::REQUEST_NOT_APPROVABLE,
        }
    }

    fn refuse(&mut self, code: &'static str, denied: Vec<String>) -> Interception {
        self.refusal = code;
        Interception::Refuse(denied)
    }

    /// The refusal code of the latest `Interception::Refuse`.
    pub(crate) fn refusal(&self) -> &'static str {
        self.refusal
    }

    pub(crate) fn arm(&mut self) {
        self.phase = Phase::Recording;
    }

    pub(crate) fn stop_recording(&mut self) {
        if self.phase == Phase::Recording {
            self.phase = Phase::Draining;
        }
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.phase == Phase::Draining
    }

    pub(crate) fn collecting(&self) -> bool {
        matches!(self.phase, Phase::Recording | Phase::Draining)
    }

    // Only Network.requestWillBeSent carries the loader and the initiator stack.
    // Either event can arrive first. Fetch pauses wait for proof, never for egress.
    pub(crate) fn record(&mut self, event: &Value, target: Target<'_>) -> Vec<String> {
        if event["sessionId"] != target.session {
            return Vec::new();
        }
        let params = &event["params"];
        match event["method"].as_str() {
            Some("Network.requestWillBeSent") if self.phase != Phase::Idle => {
                let request = &params["request"];
                if params["frameId"] != target.frame
                    || params["loaderId"] != self.loader
                    || params.get("redirectResponse").is_some()
                    || !is_script_request(&params["type"])
                    || matches!(request["method"].as_str(), Some("GET" | "HEAD") | None)
                {
                    return Vec::new();
                }
                let Some(id) = bounded_id(&params["requestId"]) else {
                    return self.cancel();
                };
                let proof = self.request_proof(params, request);
                if !self.collecting() {
                    // A second write can be delivered while the first waits
                    // for approval or before its connector writes HTTP bytes.
                    if matches!(proof, RequestProof::Action(_))
                        && self.held.as_ref().is_some_and(|held| held.network_id != id)
                    {
                        return self.cancel();
                    }
                    return Vec::new();
                }
                match self.correlations.remove(id) {
                    Some(Correlation::Pause(pause)) => {
                        let fetch_id = pause.fetch_id.clone();
                        if let Some(mut denied) = self.pair(proof, pause) {
                            denied.push(fetch_id);
                            return denied;
                        }
                    }
                    None if self.correlations.len() < MAX_CORRELATIONS => {
                        self.correlations
                            .insert(id.to_owned(), Correlation::Request(proof));
                    }
                    Some(Correlation::RejectedPause)
                        if matches!(proof, RequestProof::Unrelated) => {}
                    _ => return self.cancel(),
                }
            }
            Some("Network.loadingFailed") => {
                if let Some(id) = bounded_id(&params["requestId"]) {
                    if let Some(entry) = self.correlations.get_mut(id)
                        && !matches!(entry, Correlation::RejectedPause)
                    {
                        *entry = Correlation::Request(RequestProof::Unrelated);
                    }
                    if self
                        .held
                        .as_ref()
                        .is_some_and(|post| post.network_id == id && !post.detached)
                    {
                        self.held = None; // Chromium has already discarded this interception.
                        return self.cancel();
                    }
                }
            }
            Some("Page.frameNavigated") => {
                let frame = &params["frame"];
                if frame["id"] == target.frame && frame["loaderId"] != self.loader {
                    return self.cancel();
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn request_proof(&self, params: &Value, request: &Value) -> RequestProof {
        let initiator = &params["initiator"];
        let from_click = initiator["type"] == "script"
            && initiator["stack"]["callFrames"]
                .as_array()
                .is_some_and(|frames| {
                    frames
                        .iter()
                        .any(|frame| frame["scriptId"].as_str() == Some(self.script_id.as_str()))
                });
        if !from_click {
            return RequestProof::Unrelated;
        }
        // Even an ineligible request from the click makes partial approval ambiguous.
        RequestProof::Action((|| {
            let destination = request_url(request)?;
            if destination.origin() != self.document.origin() {
                return None;
            }
            Some((destination, WritePayload::from_cdp(request)?))
        })())
    }

    // Some rejects the current pause as well as any returned IDs.
    fn pair(&mut self, proof: RequestProof, pause: HeldWrite) -> Option<Vec<String>> {
        match proof {
            RequestProof::Unrelated => Some(Vec::new()),
            RequestProof::Action(Some((url, payload)))
                if self.held.is_none() && pause.destination == url && pause.payload == payload =>
            {
                self.held = Some(pause);
                None
            }
            RequestProof::Action(_) => Some(self.cancel()),
        }
    }

    pub(crate) fn intercept(
        &mut self,
        event: &Value,
        target: Target<'_>,
        scope: &Scope,
    ) -> Interception {
        let params = &event["params"];
        let request = &params["request"];
        if !self.collecting()
            || event["sessionId"] != target.session
            || matches!(request["method"].as_str(), Some("GET" | "HEAD"))
            || params["frameId"] != target.frame
            || !is_script_request(&params["resourceType"])
        {
            return Interception::Ignore;
        }
        let Some(id) = bounded_id(&params["networkId"]) else {
            return Interception::Ignore;
        };
        let prior = self.correlations.remove(id);
        if matches!(prior, Some(Correlation::Request(RequestProof::Unrelated))) {
            return self.refuse(crate::warnings::BACKGROUND_WRITE_BLOCKED, Vec::new());
        }
        if let Some(Correlation::Pause(previous)) = prior {
            let mut denied = self.cancel();
            denied.push(previous.fetch_id);
            return self.refuse(crate::warnings::REQUEST_NOT_APPROVABLE, denied);
        }
        if matches!(prior, Some(Correlation::RejectedPause)) {
            self.correlations
                .insert(id.to_owned(), Correlation::RejectedPause);
            return self.refuse(crate::warnings::REQUEST_NOT_APPROVABLE, Vec::new());
        }
        let Some(pause) = paused_write(params, id, scope, false) else {
            if prior.is_none() && self.correlations.len() < MAX_CORRELATIONS {
                self.correlations
                    .insert(id.to_owned(), Correlation::RejectedPause);
                return self.refuse(crate::warnings::REQUEST_NOT_APPROVABLE, Vec::new());
            }
            { let denied = self.cancel(); return self.refuse(crate::warnings::REQUEST_NOT_APPROVABLE, denied); }
        };
        match prior {
            Some(Correlation::Request(proof)) => match self.pair(proof, pause) {
                None => Interception::Park,
                Some(denied) => self.refuse(crate::warnings::REQUEST_NOT_APPROVABLE, denied),
            },
            None if self.correlations.len() < MAX_CORRELATIONS => {
                self.correlations
                    .insert(id.to_owned(), Correlation::Pause(pause));
                Interception::Park
            }
            _ => { let denied = self.cancel(); self.refuse(crate::warnings::REQUEST_NOT_APPROVABLE, denied) }
        }
    }

    pub(crate) fn seal(&mut self) -> Option<PageWritePreview> {
        if self
            .correlations
            .values()
            .any(|value| !matches!(value, Correlation::Request(RequestProof::Unrelated)))
        {
            // The caller cancels any parked request. An unresolved candidate
            // must not turn a multi-request action into a one-request approval.
            return None;
        }
        let post = self.held.as_ref()?;
        self.phase = Phase::Held;
        Some(PageWritePreview {
            destination: post.destination.clone(),
            body_bytes: post.payload.body.len(),
            binding: post.binding,
            deadline: self.deadline,
            payload: post.payload.clone(),
        })
    }

    fn claim(&mut self, binding: [u8; 32]) -> Option<HeldWrite> {
        let post = self.held.as_ref()?;
        if self.phase != Phase::Held || post.binding != binding {
            return None;
        }
        self.phase = Phase::Sending;
        Some(post.clone())
    }

    /// The destination and bytes of the form submission this window kept, if it kept one.
    pub(crate) fn held_submission(&self) -> Option<(Url, Vec<u8>)> {
        self.held
            .as_ref()
            .filter(|post| post.detached)
            .map(|post| (post.destination.clone(), post.payload.body.clone()))
    }

    /// Whether the write with this binding is still paused here, waiting for its decision.
    pub(crate) fn holds(&self, binding: &[u8; 32]) -> bool {
        self.phase == Phase::Held
            && Instant::now() < self.deadline
            && self.held.as_ref().is_some_and(|post| &post.binding == binding)
    }

    fn sending(&self, binding: &[u8; 32]) -> bool {
        self.phase == Phase::Sending
            && self
                .held
                .as_ref()
                .is_some_and(|post| &post.binding == binding)
    }

    pub(crate) fn cancel(&mut self) -> Vec<String> {
        self.phase = Phase::Idle;
        std::mem::take(&mut self.correlations)
            .into_values()
            .filter_map(|value| match value {
                Correlation::Pause(pause) => Some(pause.fetch_id),
                Correlation::Request(_) | Correlation::RejectedPause => None,
            })
            .chain(
                self.held
                    .take()
                    .filter(|post| !post.detached)
                    .map(|post| post.fetch_id),
            )
            .collect()
    }

    /// Keeps the bytes of a main-frame form submission as the one write of the interaction that is
    /// being captured. The caller aborts the browser's navigation in every case. An error names the
    /// refusal code and the paused requests that are given up with it.
    pub(crate) fn capture_submission(
        &mut self,
        event: &Value,
        scope: &Scope,
        expected: Option<&Url>,
    ) -> std::result::Result<(), (&'static str, Vec<String>)> {
        if !self.collecting() {
            // A submission while an earlier write waits, or outside any interaction.
            return Err((crate::warnings::METHOD_REQUIRES_APPROVAL, Vec::new()));
        }
        let params = &event["params"];
        let other_candidate = self.held.is_some()
            || self
                .correlations
                .values()
                .any(|value| !matches!(value, Correlation::Request(RequestProof::Unrelated)));
        let pause = bounded_id(&params["networkId"])
            .filter(|_| !other_candidate)
            .and_then(|id| paused_write(params, id, scope, true))
            .filter(|pause| {
                pause.payload.media == Some(network::WriteMedia::Form)
                    && expected == Some(&pause.destination)
                    && pause.destination.origin() == self.document.origin()
            });
        match pause {
            Some(pause) => {
                self.held = Some(pause);
                Ok(())
            }
            // One interaction, one write: an ambiguous set is refused whole.
            None => Err((crate::warnings::REQUEST_NOT_APPROVABLE, self.cancel())),
        }
    }
}

fn paused_write(
    params: &Value,
    network_id: &str,
    scope: &Scope,
    navigation: bool,
) -> Option<HeldWrite> {
    if params.get("responseStatusCode").is_some() || params.get("responseErrorReason").is_some() {
        return None;
    }
    let request = &params["request"];
    let fetch_id = bounded_id(&params["requestId"])?;
    let destination = scope.route(request["url"].as_str()?, true).ok()?;
    let payload = WritePayload::from_cdp(request)?;
    let headers = write_headers(request, &destination, payload.body.len(), navigation)?;
    let header_fields = headers.to_string();
    let mut binding = Sha256::new();
    for field in [
        fetch_id.as_bytes(),
        destination.as_str().as_bytes(),
        payload.method.as_bytes(),
        payload
            .content_type
            .as_deref()
            .unwrap_or_default()
            .as_bytes(),
        &payload.body,
        header_fields.as_bytes(),
    ] {
        binding.update((field.len() as u64).to_be_bytes());
        binding.update(field);
    }
    Some(HeldWrite {
        fetch_id: fetch_id.to_owned(),
        network_id: network_id.to_owned(),
        destination,
        headers,
        payload,
        binding: binding.finalize().into(),
        detached: navigation,
    })
}

fn bounded_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
}

fn is_script_request(value: &Value) -> bool {
    matches!(value.as_str(), Some("Fetch" | "XHR"))
}

fn request_url(request: &Value) -> Option<Url> {
    let raw = request["url"].as_str()?;
    if raw.len() > 8192 {
        return None;
    }
    Url::parse(raw).ok()
}

impl Chromium {
    pub(crate) fn start_page_write_capture(
        &mut self,
        document: &str,
        loader: &str,
        script_id: String,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let document = Url::parse(document).map_err(|_| Error::Stale)?;
        self.command(
            "Network.enable",
            json!({"maxPostDataSize":MAX_BODY + 1}),
            until,
            cancel,
        )?;
        self.active.as_mut().ok_or(Error::Unsupported)?.write =
            Some(Window::new(document, loader.to_owned(), script_id));
        Ok(())
    }

    pub(crate) fn finish_page_write_capture(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<Option<PageWritePreview>> {
        let target = Target {
            session: &self.session,
            frame: &self.frame,
        };
        let cdp = self.cdp.as_mut().ok_or(Error::Browser)?;
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        active.settle(cdp, target, Instant::now() + OPERATION, cancel)?;
        let sound = active.judge_submission();
        let mut preview = active.write.as_mut().filter(|_| sound).and_then(Window::seal);
        if let Some(held) = preview.as_ref().filter(|_| active.hold.form_gets_only()) {
            // A session that holds no writes only captures to carry out a GET form submission:
            // any write the same interaction sent is refused (and reported) like every other.
            active.ledger.record(
                crate::warnings::METHOD_REQUIRES_APPROVAL,
                Some(held.destination.as_str()),
                "fetch",
                held.method(),
            );
            preview = None;
        }
        if preview.is_none() {
            active.cancel_page_write(cdp, target)?;
        }
        Ok(preview)
    }

    pub fn cancel_page_write(&mut self) {
        let target = Target {
            session: &self.session,
            frame: &self.frame,
        };
        if let (Some(active), Some(cdp)) = (self.active.as_mut(), self.cdp.as_mut())
            && active.cancel_page_write(cdp, target).is_err()
        {
            self.close();
        }
    }

    /// Sends only the request that matches the approval binding, then fulfills
    /// that same paused renderer request. The binding cannot be used twice.
    pub fn submit_page_write_with_guard(
        &mut self,
        binding: [u8; 32],
        cancel: &AtomicBool,
        approval_deadline: Instant,
        authorize: &impl Fn() -> bool,
    ) -> Result<u16> {
        let Some(watch) = self
            .active
            .as_ref()
            .and_then(|active| active.write.as_ref())
        else {
            return Err(Error::Stale);
        };
        let until = watch
            .deadline
            .min(approval_deadline)
            .min(Instant::now() + OPERATION);
        let document = watch.document.clone();
        let loader = watch.loader.clone();
        if let Err(error) = self.verify_page_write_document(&document, &loader, until, cancel) {
            self.cancel_page_write();
            return Err(error);
        }
        if !authorize() {
            self.cancel_page_write();
            return Err(Error::Denied);
        }
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        let Some(post) = active.write.as_mut().and_then(|watch| watch.claim(binding)) else {
            self.cancel_page_write();
            return Err(Error::Stale);
        };
        let scope = active.scope.clone();
        let authenticated = active.handoff_origin.clone().filter(|origin| {
            active.handoff_authenticated && *origin == post.destination.origin()
        });
        let authorize_send = || {
            if !authorize() {
                return Err(Error::Denied);
            }
            // Connection setup may have given the renderer time to abort
            // the fetch or leave this document. Process queued CDP events
            // through a frame-tree response before writing any HTTP bytes.
            self.verify_page_write_document(&document, &loader, until, cancel)?;
            if !self.active.as_ref().and_then(|active| active.write.as_ref())
                .is_some_and(|watch| watch.sending(&binding))
            {
                return Err(Error::Stale);
            }
            if !authorize() {
                return Err(Error::Denied);
            }
            Ok(())
        };
        let response = if let Some(origin) = &authenticated {
            network::fetch_in_browser_session(
                &scope, &post.destination, post.payload.method(), Some(&post.headers),
                origin, None, until, cancel, authorize_send,
            )
        } else {
            network::fetch_with_guard(
                &scope, &post.destination, post.payload.method(), Some(&post.headers),
                until, cancel, authorize_send,
            )
        };
        let result = response.and_then(|response| {
            if post.detached {
                // The form's own navigation was aborted when it was held: the answer is reported, not rendered.
                return Ok(response.status);
            }
            if (300..400).contains(&response.status) {
                return Err(Error::WriteUncertain);
            }
            let headers = scoped::renderer_headers_with_handoff(&response, false, true, authenticated.is_some());
            let body = STANDARD.encode(&response.body);
            self.command(
                "Fetch.fulfillRequest",
                json!({
                    "requestId":post.fetch_id,"responseCode":response.status,
                    "responseHeaders":headers,"body":body
                }),
                until,
                cancel,
            )
            .map_err(|_| Error::WriteUncertain)?;
            Ok(response.status)
        });
        if result.is_ok()
            && let Some(watch) = self
                .active
                .as_mut()
                .and_then(|active| active.write.as_mut())
        {
            watch.held = None;
        }
        self.cancel_page_write();
        result
    }

    fn verify_page_write_document(
        &mut self,
        document: &Url,
        loader: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        match self.live_dom_loader(document.as_str(), until, cancel) {
            Ok(current) if current == loader => Ok(()),
            Ok(_) | Err(Error::Denied) => Err(Error::Stale),
            Err(error) => Err(error),
        }
    }
}

impl WritePayload {
    pub(crate) fn method(&self) -> network::Method<'_> {
        network::Method::Write {
            verb: self.method,
            body: &self.body,
            content_type: self.content_type.as_deref(),
        }
    }

    pub(crate) fn from_cdp(request: &Value) -> Option<Self> {
        let method = network::write_verb(request["method"].as_str()?)?;
        let mut content_type = None;
        for (name, value) in request["headers"].as_object()? {
            if name.eq_ignore_ascii_case("content-type") {
                if content_type.is_some() {
                    return None;
                }
                content_type = Some(value.as_str()?);
            }
        }
        if content_type.is_some()
            && !request
                .get("postDataEntries")
                .and_then(Value::as_array)
                .is_some_and(|entries| !entries.is_empty())
        {
            // Chromium may omit all body fields for a streamed upload.
            // A body-bearing header alone cannot prove an empty write.
            return None;
        }
        let body = body_bytes(request)?;
        let media = network::validate_write(method, &body, content_type).ok()?;
        Some(Self {
            method,
            content_type: content_type.map(str::to_owned),
            media,
            body,
        })
    }
}

fn body_bytes(request: &Value) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let has_body = request
        .get("hasPostData")
        .map_or(Some(false), Value::as_bool)?;
    let text = request.get("postData").map_or(Some(""), Value::as_str)?;
    let Some(entries) = request.get("postDataEntries") else {
        return (!has_body && text.is_empty()).then_some(bytes);
    };
    let entries = entries.as_array()?;
    if entries.len() > 16 || (entries.is_empty() && (has_body || !text.is_empty())) {
        return None;
    }
    for entry in entries {
        let object = entry.as_object()?;
        let raw = object.get("bytes")?.as_str()?;
        if object.len() != 1 || raw.len() > (MAX_BODY - bytes.len()).div_ceil(3) * 4 {
            return None;
        }
        STANDARD.decode_vec(raw, &mut bytes).ok()?;
        if bytes.len() > MAX_BODY {
            return None;
        }
    }
    if request.get("postData").is_some() && text.as_bytes() != bytes {
        return None;
    }
    Some(bytes)
}

fn write_headers(
    request: &Value,
    destination: &Url,
    length: usize,
    navigation: bool,
) -> Option<Value> {
    let headers = request["headers"].as_object()?;
    let mut forwarded = json!({});
    let mut seen = BTreeSet::new();
    for (name, value) in headers {
        let name = name.to_ascii_lowercase();
        let value = value.as_str()?;
        if !seen.insert(name.clone()) || value.len() > 2048 || value.chars().any(char::is_control) {
            return None;
        }
        match name.as_str() {
            "content-type" => {} // Bound and validated by WritePayload.
            "content-length" if value.parse::<usize>().ok()? == length => {}
            "origin" if value == destination.origin().ascii_serialization() => {}
            // A sandboxed document that sends no referrer submits its form with an opaque origin.
            "origin" | "upgrade-insecure-requests" if navigation && matches!(value, "null" | "1") => {}
            "accept" | "accept-language" | "user-agent" => forwarded[name] = json!(value),
            "referer" | "sec-ch-ua" | "sec-ch-ua-mobile" | "sec-ch-ua-platform"
            | "sec-fetch-dest" | "sec-fetch-mode" | "sec-fetch-site" => {}
            _ => return None,
        }
    }
    Some(forwarded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BrowserOptions;

    fn submission(id: &str, url: &str, content_type: &str, body: &str) -> Value {
        json!({"method":"Fetch.requestPaused","sessionId":"session","params":{
            "requestId":format!("{id}-pause"),"networkId":id,"frameId":"frame","resourceType":"Document",
            "request":{"url":url,"method":"POST","hasPostData":true,"postData":body,
                "postDataEntries":[{"bytes":STANDARD.encode(body)}],
                "headers":{"Content-Type":content_type,"Origin":"null","Upgrade-Insecure-Requests":"1",
                    "Accept":"text/html","User-Agent":"fixture"}}
        }})
    }

    #[test]
    fn a_form_submission_is_kept_only_as_the_expected_single_write_of_a_collecting_window() {
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            resource_origins: Vec::new(),
            allow_loopback: false,
            javascript: true,
        })
        .unwrap();
        let target = Target { session: "session", frame: "frame" };
        let expected = Url::parse("https://example.com/save").unwrap();
        let form = "application/x-www-form-urlencoded";
        let window = || Window::new(document.clone(), "loader".into(), SCRIPT.into());
        let post = submission("n1", "https://example.com/save", form, "title=t&op=go");

        // Outside a capture nothing is kept.
        let mut idle = window();
        assert!(idle.capture_submission(&post, &scope, Some(&expected)).is_err());
        assert!(idle.seal().is_none());

        // The expected destination with a form body is held, detached from the aborted navigation.
        let mut held = window();
        held.arm();
        held.stop_recording();
        assert!(held.capture_submission(&post, &scope, Some(&expected)).is_ok());
        let failed = json!({"method":"Network.loadingFailed","sessionId":"session","params":{"requestId":"n1"}});
        assert!(held.record(&failed, target).is_empty());
        let preview = held.seal().expect("held");
        assert_eq!(preview.body(), b"title=t&op=go");
        assert_eq!(preview.method(), "POST");
        assert!(held.holds(&preview.binding));
        // Giving it up has no paused request to deny, and ends the hold.
        assert!(held.cancel().is_empty());
        assert!(!held.holds(&preview.binding));

        // No expectation, another destination, another origin, multipart, or a second write: refused whole.
        for (url, kind, expectation) in [
            ("https://example.com/save", form, None),
            ("https://example.com/other", form, Some(&expected)),
            ("https://other.example/save", form, Some(&expected)),
            ("https://example.com/save", "multipart/form-data; boundary=x", Some(&expected)),
        ] {
            let mut refused = window();
            refused.arm();
            let event = submission("n2", url, kind, "title=t");
            let error = refused.capture_submission(&event, &scope, expectation).unwrap_err();
            assert_eq!(error.0, crate::warnings::REQUEST_NOT_APPROVABLE, "{url} {kind}");
            assert!(refused.seal().is_none());
        }
        let mut twice = window();
        twice.arm();
        assert!(twice.capture_submission(&post, &scope, Some(&expected)).is_ok());
        let second = submission("n3", "https://example.com/save", form, "title=t&op=go");
        assert!(twice.capture_submission(&second, &scope, Some(&expected)).is_err());
        assert!(twice.seal().is_none());
    }

    const SCRIPT: &str = "trusted-isolated-script";

    fn request_event(id: &str, request: &Value, script_id: &str) -> Value {
        json!({"method":"Network.requestWillBeSent","sessionId":"session","params":{
            "requestId":id,"loaderId":"loader","frameId":"frame","type":"XHR","request":request,
            "initiator":{"type":"script","stack":{"callFrames":[{"scriptId":script_id,"url":"adl-dom-action.js"}]}}
        }})
    }

    fn pause_event(id: &str, request: &Value) -> Value {
        json!({"method":"Fetch.requestPaused","sessionId":"session","params":{
            "requestId":format!("{id}-pause"),"networkId":id,"frameId":"frame",
            "resourceType":"XHR","request":request
        }})
    }

    #[test]
    fn correlates_a_proven_click_after_dispatch_in_either_event_order() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        let request = json!({"method":"PATCH","url":"https://example.com/save",
            "postDataEntries":[{"bytes":"e30="}],"headers":{"Content-Type":"application/json"}});
        for pause_first in [false, true] {
            let mut window = Window::new(document.clone(), "loader".into(), SCRIPT.into());
            window.arm();
            window.stop_recording();
            let network = request_event("matching", &request, SCRIPT);
            let pause = pause_event("matching", &request);
            if pause_first {
                assert!(matches!(
                    window.intercept(&pause, target, &scope),
                    Interception::Park
                ));
                assert!(
                    window.seal().is_none(),
                    "a parked request without proof is not approvable"
                );
                assert!(window.record(&network, target).is_empty());
            } else {
                assert!(window.record(&network, target).is_empty());
                assert!(
                    window.seal().is_none(),
                    "proof without the matching pause is not approvable"
                );
                assert!(matches!(
                    window.intercept(&pause, target, &scope),
                    Interception::Park
                ));
            }
            let preview = window.seal().expect("the exact pair is approvable");
            assert_eq!(preview.method(), "PATCH");
            assert_eq!(preview.body(), b"{}");
            assert!(window.claim(preview.binding).is_some());
            assert!(window.claim(preview.binding).is_none());
        }
    }

    #[test]
    fn unrelated_or_async_parent_script_cannot_claim_the_click() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        let mut window = Window::new(document, "loader".into(), SCRIPT.into());
        let request = json!({"method":"DELETE","url":"https://example.com/save","headers":{}});
        window.arm();
        assert!(
            window
                .record(&request_event("real", &request, SCRIPT), target)
                .is_empty()
        );
        assert!(matches!(
            window.intercept(&pause_event("real", &request), target, &scope),
            Interception::Park
        ));
        window.stop_recording();
        // Same source name with a different ID. An asynchronous parent from
        // the action does not make a later timer part of dispatch.
        let mut async_network = request_event("timer", &request, "different-script");
        async_network["params"]["initiator"]["stack"]["parent"] =
            json!({"callFrames":[{"scriptId":SCRIPT}]});
        assert!(matches!(
            window.intercept(&pause_event("timer", &request), target, &scope),
            Interception::Park
        ));
        assert_eq!(window.record(&async_network, target), ["timer-pause"]);
        assert!(
            window.seal().is_some(),
            "unrelated traffic must not replace the actual click"
        );
        assert_eq!(window.cancel(), ["real-pause"]);
    }

    #[test]
    fn unsupported_pause_only_invalidates_a_proven_request_from_the_click() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        let request = json!({"method":"POST","url":"https://example.com/save",
            "postDataEntries":[{"bytes":"e30="}],"headers":{"Content-Type":"application/json"}});
        let mut invalid = request.clone();
        invalid["headers"]["Content-Type"] = json!("application/octet-stream");
        for (script_id, same_click) in [(SCRIPT, true), ("timer", false)] {
            for pause_first in [false, true] {
                let mut window = Window::new(document.clone(), "loader".into(), SCRIPT.into());
                window.arm();
                window.stop_recording();
                window.record(&request_event("valid", &request, SCRIPT), target);
                assert!(matches!(
                    window.intercept(&pause_event("valid", &request), target, &scope),
                    Interception::Park
                ));
                let network = request_event("invalid", &invalid, script_id);
                let pause = pause_event("invalid", &invalid);
                let denied = if pause_first {
                    assert!(matches!(window.intercept(&pause, target, &scope),
                        Interception::Refuse(denied) if denied.is_empty()));
                    assert!(window.seal().is_none());
                    window.record(
                        &json!({"method":"Network.loadingFailed","sessionId":"session",
                        "params":{"requestId":"invalid"}}),
                        target,
                    );
                    window.record(&network, target)
                } else {
                    assert!(window.record(&network, target).is_empty());
                    match window.intercept(&pause, target, &scope) {
                        Interception::Refuse(denied) => denied,
                        _ => panic!("an unsupported pause must be denied"),
                    }
                };
                assert_eq!(window.seal().is_none(), same_click);
                assert_eq!(
                    denied,
                    if same_click {
                        vec!["valid-pause"]
                    } else {
                        vec![]
                    }
                );
            }
        }
    }

    #[test]
    fn a_second_proven_write_after_seal_invalidates_the_binding() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        let request = json!({"method":"DELETE","url":"https://example.com/save","headers":{}});
        for sending in [false, true] {
            let mut window = Window::new(document.clone(), "loader".into(), SCRIPT.into());
            window.arm();
            window.stop_recording();
            window.record(&request_event("first", &request, SCRIPT), target);
            assert!(matches!(
                window.intercept(&pause_event("first", &request), target, &scope),
                Interception::Park
            ));
            let binding = window.seal().unwrap().binding;
            if sending {
                assert!(window.claim(binding).is_some());
                assert!(window.sending(&binding));
            }
            assert!(
                window
                    .record(&request_event("timer", &request, "independent"), target)
                    .is_empty()
            );
            assert_eq!(
                window.record(&request_event("second", &request, SCRIPT), target),
                ["first-pause"]
            );
            assert!(window.claim(binding).is_none());
            assert!(!window.sending(&binding));
        }
    }

    #[test]
    fn failed_request_cannot_be_claimed_by_a_later_pause() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        let mut window = Window::new(document, "loader".to_owned(), SCRIPT.into());
        let request = json!({
            "method":"POST",
            "url":"https://example.com/save",
            "postDataEntries":[{"bytes":"e30="}],
            "headers":{"Content-Type":"application/json"}
        });
        window.arm();
        window.record(&request_event("failed", &request, SCRIPT), target);
        assert!(window.correlations.contains_key("failed"));
        window.record(&json!({
            "method":"Network.loadingFailed","sessionId":"session","params":{"requestId":"failed"}
        }), target);
        window.stop_recording();
        let pause = json!({
            "method":"Fetch.requestPaused","sessionId":"session","params":{
                "requestId":"pause","networkId":"failed","frameId":"frame",
                "resourceType":"XHR","request":request
            }
        });
        assert!(matches!(
            window.intercept(&pause, target, &scope),
            Interception::Refuse(denied) if denied.is_empty()
        ));
        assert!(window.seal().is_none());
    }

    #[test]
    fn an_unresolved_second_correlation_blocks_approval_of_the_first_pause() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        let mut window = Window::new(document, "loader".to_owned(), SCRIPT.into());
        let request = json!({
            "method":"POST",
            "url":"https://example.com/save",
            "postDataEntries":[{"bytes":"e30="}],
            "headers":{"Content-Type":"application/json"}
        });
        window.arm();
        for id in ["first", "unresolved"] {
            window.record(
                &json!({
                    "method":"Network.requestWillBeSent","sessionId":"session","params":{
                        "requestId":id,"loaderId":"loader","frameId":"frame",
                        "type":"XHR","request":request,
                        "initiator":{"type":"script","stack":{"callFrames":[{"scriptId":SCRIPT}]}}
                    },
                }),
                target,
            );
        }
        window.stop_recording();
        let first = json!({
            "method":"Fetch.requestPaused","sessionId":"session","params":{
                "requestId":"first-pause","networkId":"first","frameId":"frame",
                "resourceType":"XHR","request":request,
            },
        });
        assert!(matches!(
            window.intercept(&first, target, &scope),
            Interception::Park
        ));
        assert!(window.seal().is_none());
        assert_eq!(window.cancel(), ["first-pause"]);
    }

    #[test]
    fn validates_chromium_bodyless_and_utf8_payload_shapes() {
        let mut deletion = json!({"method":"DELETE","headers":{}});
        let payload = WritePayload::from_cdp(&deletion).unwrap();
        assert_eq!(payload.method, "DELETE");
        assert!(payload.body.is_empty());
        assert!(payload.media.is_none());
        deletion["hasPostData"] = json!(true);
        assert!(WritePayload::from_cdp(&deletion).is_none());

        let body = "作業完了";
        let mut patch = json!({
            "method":"PATCH",
            "headers":{"Content-Type":"text/plain;charset=UTF-8"},
            "postDataEntries":[{"bytes":STANDARD.encode(body)}],
            "postData":body,
        });
        let payload = WritePayload::from_cdp(&patch).unwrap();
        assert_eq!(payload.body, body.as_bytes());
        assert_eq!(payload.media, Some(network::WriteMedia::Text));
        let mut header_only = patch.clone();
        header_only
            .as_object_mut()
            .unwrap()
            .remove("postDataEntries");
        header_only.as_object_mut().unwrap().remove("postData");
        assert!(WritePayload::from_cdp(&header_only).is_none());
        patch["postData"] = json!("conflicting");
        assert!(WritePayload::from_cdp(&patch).is_none());
    }

    #[test]
    fn mismatched_method_or_mime_in_the_pause_cannot_use_the_recorded_proof() {
        let target = Target {
            session: "session",
            frame: "frame",
        };
        let document = Url::parse("https://example.com/").unwrap();
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec![document.origin().ascii_serialization()],
            ..Default::default()
        })
        .unwrap();
        for (field, replacement) in [
            ("method", json!("PATCH")),
            (
                "headers",
                json!({"Content-Type":"application/json;charset=UTF-8"}),
            ),
        ] {
            let mut window = Window::new(document.clone(), "loader".to_owned(), SCRIPT.into());
            let request = json!({"method":"PUT","url":"https://example.com/save",
                "postDataEntries":[{"bytes":"e30="}],"headers":{"Content-Type":"application/json"}});
            window.arm();
            window.record(&request_event("matched", &request, SCRIPT), target);
            window.stop_recording();
            let mut changed = request;
            changed[field] = replacement;
            let pause = json!({"method":"Fetch.requestPaused","sessionId":"session","params":{
                "requestId":"pause","networkId":"matched","frameId":"frame","resourceType":"XHR","request":changed
            }});
            assert!(matches!(
                window.intercept(&pause, target, &scope),
                Interception::Refuse(denied) if denied.is_empty()
            ));
            assert!(window.seal().is_none());
        }
    }
}
