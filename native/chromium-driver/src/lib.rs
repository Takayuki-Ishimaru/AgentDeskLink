use std::collections::BTreeSet;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

mod action_hold;
mod capture;
mod cdp;
mod control_choices;
mod control_context;
mod cross_origin;
mod document_identity;
mod dom_interaction;
mod drag;
mod form;
mod frame_policy;
mod frame_proof;
mod gesture_dispatch;
mod guarded_input;
mod handoff;
mod http;
mod launch;
mod network;
mod process;
mod request_hold;
mod scope;
mod scoped;
mod scroll;
mod scroll_region;
mod semantic_url;
mod semantics;
mod snapshot;
mod trusted_click;
mod trusted_press;
pub mod warnings;

pub use adl_browser_runtime::PressKey;
pub use capture::{BrowserCapture, valid_mask_selector};
pub use control_choices::{INLINE_OPTIONS, ListedOption, OptionList, SemanticOption};
pub use cross_origin::take_refused_redirect_origin;
pub use dom_interaction::valid_fill_text;
pub use dom_interaction::{ControlAccess, SelectorAction, SelectorRule, valid_select_text};
pub use gesture_dispatch::{
    GestureBox, GestureGeometry, GestureKind, GestureOutcome, GesturePoint, GestureRefusal, GestureRun,
    GestureSurface, GestureViewport, valid_gesture_selector, validate_gesture,
};
pub use form::{FormDescriptor, FormField, FormPreview, SubmitResult};
pub use handoff::HandoffControl;
pub use launch::{BrowserLaunch, BrowserLaunchMode};
#[cfg(unix)]
pub use process::{
    enable_guard as enable_chromium_process_guard,
    guard_cleanup_succeeded as chromium_process_guard_cleanup_succeeded,
    run_guard as run_chromium_process_guard,
};
pub use network::WriteMedia;
pub use network::{BrowserProxy, StreamedResponse, stream_https_get};
pub use request_hold::PageWritePreview;
pub use scope::{private_address, public_address};
pub use scroll::ScrollDirection;
pub use semantics::{
    RangeFacts, ReadingRole, ReadingRow, Step,
    LocatorRole, SemanticElement, SemanticKind, SemanticSnapshot, normalize_locator_text,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DriverError {
    InvalidInput,
    Stale,
    Denied,
    SelectorDenied,
    Unsupported,
    Limit,
    Cancelled,
    Timeout,
    Browser,
    Transport,
    InteractionInterrupted,
    InteractionUncertain,
    WriteUncertain,
}

impl std::fmt::Display for DriverError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::InvalidInput => "Invalid browser input",
            Self::Stale => "The native browser document or form has changed",
            Self::Denied => "The native browser scope denied the request",
            Self::SelectorDenied => "The configured browser control rule denied the request",
            Self::Unsupported => "This document is not supported by the native browser",
            Self::Limit => "A native browser resource limit was exceeded",
            Self::Cancelled => "The native browser request was cancelled",
            Self::Timeout => "The native browser request timed out",
            Self::Browser => "Chromium is unavailable",
            Self::Transport => "The native browser transport failed",
            Self::InteractionInterrupted => {
                "A page event handler may have run before the browser interaction stopped"
            }
            Self::InteractionUncertain => "The local browser interaction may have been applied",
            Self::WriteUncertain => "The approved form request may have reached the website",
        })
    }
}

impl std::error::Error for DriverError {}

pub type Result<T> = std::result::Result<T, DriverError>;

#[derive(Clone, Debug, Default)]
pub struct BrowserOptions {
    pub allowed_origins: Vec<String>,
    pub resource_origins: Vec<String>,
    pub allow_loopback: bool,
    pub javascript: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub url: String,
    #[serde(skip)]
    pub document_id: String,
    pub title: String,
    #[serde(skip)]
    pub title_truncated: bool,
    pub text: String,
    #[serde(skip)]
    pub text_truncated: bool,
    pub status: u16,
}

const START: Duration = Duration::from_secs(20);
const OPERATION: Duration = Duration::from_secs(5);
const SCOPED_OPERATION: Duration = Duration::from_secs(15);
static NO_CANCEL: AtomicBool = AtomicBool::new(false);

fn check(until: Instant, cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(DriverError::Cancelled);
    }
    if Instant::now() >= until {
        return Err(DriverError::Timeout);
    }
    Ok(())
}

/// One isolated Chromium session. Rust mediates its network requests.
pub struct Chromium {
    cdp: Option<cdp::Cdp>,
    process: Option<process::Child>,
    profile: Option<tempfile::TempDir>,
    blocked_proxy: Option<TcpListener>,
    origin: Option<http::Route>,
    active: Option<scoped::Active>,
    pending_form: Option<form::Prepared>,
    semantic_refs: semantics::References,
    /// The next semantic capture also reads the document structure (one-shot).
    structure_request: bool,
    selector_controls: Option<Vec<SelectorRule>>,
    history: scoped::history::Ledger,
    handoff: Option<handoff::Manual>,
    gestures: gesture_dispatch::Proofs,
    current: Option<(String, u16)>,
    /// A navigation moved the session to another origin (see `cross_origin`); taken once.
    origin_changed: bool,
    session: String,
    frame: String,
}

impl Chromium {
    pub fn open(executable: &Path, url: &str) -> Result<Self> {
        Self::open_with_cancel(executable, url, &NO_CANCEL)
    }

    pub fn open_with_cancel(executable: &Path, url: &str, cancel: &AtomicBool) -> Result<Self> {
        Self::open_in_mode_with_cancel(executable, url, BrowserLaunchMode::Headless, cancel)
    }

    pub fn open_in_mode_with_cancel(
        executable: &Path,
        url: &str,
        mode: BrowserLaunchMode,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        check(Instant::now() + START, cancel)?;
        let origin = http::Route::parse(url)?;
        let mut browser = Self::start(executable, Some(origin), None, mode, cancel)?;
        browser.navigate_with_cancel(url, cancel)?;
        Ok(browser)
    }

    pub fn open_scoped_with_cancel(
        executable: &Path,
        url: &str,
        options: &BrowserOptions,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_scoped_with_launch(executable, url, options, BrowserLaunch::default(), cancel)
    }

    /// Enable trusted HTML5 drag only for an explicitly admitted numeric loopback document.
    pub fn open_scoped_with_trusted_drag(
        executable: &Path,
        url: &str,
        options: &BrowserOptions,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_scoped_with_launch(
            executable,
            url,
            options,
            BrowserLaunch {
                trusted_drag: true,
                ..BrowserLaunch::default()
            },
            cancel,
        )
    }

    /// Enable trusted pointer clicks only for an explicitly admitted numeric loopback document.
    pub fn open_scoped_with_trusted_click(
        executable: &Path,
        url: &str,
        options: &BrowserOptions,
        trusted_drag: bool,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_scoped_with_launch(
            executable,
            url,
            options,
            BrowserLaunch {
                trusted_click: true,
                trusted_drag,
                ..BrowserLaunch::default()
            },
            cancel,
        )
    }

    pub fn open_scoped_with_launch(
        executable: &Path,
        url: &str,
        options: &BrowserOptions,
        launch: BrowserLaunch,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        Self::open_scoped_policy(executable, url, options, launch, false, cancel)
    }

    pub fn open_scoped_for_handoff(
        executable: &Path,
        url: &str,
        options: &BrowserOptions,
        launch: BrowserLaunch,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        if launch.mode != BrowserLaunchMode::Visible || !options.javascript {
            return Err(DriverError::Unsupported);
        }
        Self::open_scoped_policy(executable, url, options, launch, true, cancel)
    }

    fn open_scoped_policy(
        executable: &Path,
        url: &str,
        options: &BrowserOptions,
        launch: BrowserLaunch,
        handoff_capable: bool,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        check(Instant::now() + START, cancel)?;
        let BrowserLaunch {
            mode,
            trusted_click,
            trusted_drag,
            compatibility_input,
            guarded_input,
            proxy,
            private_network,
            any_resource_origin,
            navigation_origins,
            any_navigation_origin,
            direct_navigation,
        } = launch;
        // A visible window can receive human input indistinguishable from an
        // armed protocol event. The trusted receipt path requires headless.
        if mode == BrowserLaunchMode::Visible
            && (trusted_click || trusted_drag || compatibility_input)
        {
            return Err(DriverError::Unsupported);
        }
        // Guarded input proves its events in the page's isolated world, and a manual handoff
        // gives the window to a human.
        if guarded_input
            && (mode == BrowserLaunchMode::Visible || handoff_capable || !options.javascript)
        {
            return Err(DriverError::Unsupported);
        }
        if (trusted_click || trusted_drag || compatibility_input)
            && (!options.javascript
                || !options.allow_loopback
                || options.allowed_origins.len() != 1
                || !scope::literal(url).is_some_and(|ip| ip.is_loopback()))
        {
            return Err(DriverError::Denied);
        }
        if (trusted_click || compatibility_input) && !url.starts_with("http://") {
            return Err(DriverError::Denied);
        }
        let mut scope = scope::Scope::new(options)?;
        scope.widen(private_network, any_resource_origin);
        // Privileges, injected scripts and cookies of these launches belong to one origin.
        if !(trusted_click || trusted_drag || compatibility_input || handoff_capable) {
            scope.admit_navigation(&navigation_origins, any_navigation_origin, direct_navigation)?;
        }
        let admitted = scope.route(url, true)?;
        scope.proxy = proxy;
        let mut active = scoped::Active::new(scope, options.javascript);
        if handoff_capable {
            active.handoff_origin = Some(admitted.origin());
        }
        active.trusted_click = trusted_click;
        active.trusted_drag = trusted_drag;
        active.compatibility_input = compatibility_input;
        active.guarded_input = guarded_input;
        let mut browser = Self::start(executable, None, Some(active), mode, cancel)?;
        browser.navigate_with_cancel(url, cancel)?;
        Ok(browser)
    }

    fn start(
        executable: &Path,
        origin: Option<http::Route>,
        active: Option<scoped::Active>,
        mode: BrowserLaunchMode,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let until = Instant::now() + START;
        check(until, cancel)?;
        if !executable.is_absolute() || !executable.is_file() {
            return Err(DriverError::Browser);
        }
        let profile = tempfile::Builder::new()
            .prefix("adl-chromium-")
            .tempdir()
            .map_err(|_| DriverError::Browser)?;
        // This bound port is never serviced. Chrome's fixed proxy can never relay a request,
        // and stripping its implicit loopback exemption prevents direct loopback connections.
        let blocked_proxy =
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| DriverError::Transport)?;
        let address = blocked_proxy
            .local_addr()
            .map_err(|_| DriverError::Transport)?;
        let proxy = format!("http://{address}");
        let arguments = launch::arguments(mode, &proxy, profile.path());
        let (browser_read, client_write) = process::pipe().map_err(|_| DriverError::Transport)?;
        let (client_read, browser_write) = process::pipe().map_err(|_| DriverError::Transport)?;
        let process = process::spawn(executable, arguments, browser_read, browser_write)
            .map_err(|_| DriverError::Browser)?;
        let mut browser = Self {
            process: Some(process),
            cdp: Some(cdp::Cdp::new(client_read, client_write)?),
            profile: Some(profile),
            blocked_proxy: Some(blocked_proxy),
            origin,
            active,
            pending_form: None,
            semantic_refs: semantics::References::default(),
            structure_request: false,
            selector_controls: None,
            history: scoped::history::Ledger::default(),
            handoff: None,
            gestures: gesture_dispatch::Proofs::default(),
            current: None,
            origin_changed: false,
            session: String::new(),
            frame: String::new(),
        };
        browser.configure(&proxy, mode, until, cancel)?;
        Ok(browser)
    }

    fn configure(
        &mut self,
        proxy: &str,
        mode: BrowserLaunchMode,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let cdp = self.cdp.as_mut().ok_or(DriverError::Browser)?;
        cdp.command("Browser.getVersion", json!({}), None, until, cancel)?;
        let context = cdp.command(
            "Target.createBrowserContext",
            json!({
                "disposeOnDetach": true, "proxyServer": proxy, "proxyBypassList": "<-loopback>"
            }),
            None,
            until,
            cancel,
        )?;
        let context = string(&context, "browserContextId")?;
        let visible = mode == BrowserLaunchMode::Visible;
        let trusted_click = self
            .active
            .as_ref()
            .is_some_and(|active| active.trusted_click);
        // A launch bound to its origin keeps a document that can never be reopened; a guarded
        // launch announces a reopening to the guard instead (see `guarded_input`).
        let stable_document = trusted_click
            || self
                .active
                .as_ref()
                .is_some_and(|active| active.compatibility_input);
        let announced_document = !stable_document
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.guarded_input);
        let guarded_input = stable_document || announced_document;
        let scripts = guarded_input::Scripts::new();
        cdp.command(
            "Browser.setDownloadBehavior",
            json!({"behavior":"deny", "browserContextId":context}),
            None,
            until,
            cancel,
        )?;
        if visible {
            cdp.command(
                "Browser.setDownloadBehavior",
                json!({"behavior":"deny"}),
                None,
                until,
                cancel,
            )?;
        }
        if guarded_input || visible {
            for name in ["clipboard-read", "clipboard-write"] {
                cdp.command(
                    "Browser.setPermission",
                    json!({"permission":{"name":name},"setting":"denied","browserContextId":context}),
                    None, until, cancel,
                )?;
            }
        }
        let target = launch::private_target(cdp, context, mode, until, cancel)?;
        let attach = cdp.command(
            "Target.attachToTarget",
            json!({"targetId":target,"flatten":true}),
            None,
            until,
            cancel,
        )?;
        self.session = string(&attach, "sessionId")?.to_owned();
        let session = Some(self.session.as_str());
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Page.setLifecycleEventsEnabled", json!({"enabled":true})),
            (
                "Emulation.setScriptExecutionDisabled",
                json!({"value": !self.active.as_ref().is_some_and(|active| active.javascript)}),
            ),
            ("Network.setBypassServiceWorker", json!({"bypass":true})),
            ("Network.setCacheDisabled", json!({"cacheDisabled":true})),
            (
                "Fetch.enable",
                json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
            ),
        ] {
            cdp.command(method, params, session, until, cancel)?;
        }
        if guarded_input || visible {
            cdp.command(
                "Page.setInterceptFileChooserDialog",
                json!({"enabled":true,"cancel":true}),
                session,
                until,
                cancel,
            )?;
        }
        if guarded_input {
            let source = if stable_document {
                trusted_click::STABLE_DOCUMENT
            } else {
                scripts.document.as_str()
            };
            cdp.command(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source":source}),
                session,
                until,
                cancel,
            )?;
        }
        if self.active.as_ref().is_some_and(|active| {
            active.trusted_drag
                || active.trusted_click
                || active.compatibility_input
                || active.guarded_input
        }) {
            cdp.command(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({"source":scripts.guard,"worldName":drag::WORLD}),
                session,
                until,
                cancel,
            )?;
        }
        let tree = cdp.command("Page.getFrameTree", json!({}), session, until, cancel)?;
        self.frame = string(&tree["frameTree"]["frame"], "id")?.to_owned();
        Ok(())
    }

    pub fn navigate(&mut self, url: &str) -> Result<()> {
        self.navigate_with_cancel(url, &NO_CANCEL)
    }

    /// Opens the window of one action: what the mediator refuses until `end_warning_window` belongs
    /// to that action's result. Sessions without a scoped mediator record nothing.
    pub fn begin_warning_window(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.ledger.begin_window();
        }
    }

    /// Closes the action's window and returns what it collected, what the action itself set in
    /// motion first. With `adopt` (the action failed) nothing is returned and the entries wait for
    /// the next `take_warnings`.
    pub fn end_warning_window(&mut self, adopt: bool) -> Vec<warnings::Warning> {
        self.active
            .as_mut()
            .map_or_else(Vec::new, |active| active.ledger.end_window(adopt))
    }

    /// Takes what the document had refused outside any action and nobody has been told yet, up to
    /// `max_entries` entries and about `max_bytes` bytes; the rest stays for the next call.
    pub fn take_warnings(&mut self, max_entries: usize, max_bytes: usize) -> Vec<warnings::Warning> {
        self.active
            .as_mut()
            .map_or_else(Vec::new, |active| active.ledger.take(max_entries, max_bytes))
    }

    pub fn navigate_with_cancel(&mut self, url: &str, cancel: &AtomicBool) -> Result<()> {
        self.navigate_document(url, false, cancel)
    }

    fn navigate_document(
        &mut self,
        url: &str,
        same_origin: bool,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if let Some(active) = self.active.as_ref() {
            let until = Instant::now() + SCOPED_OPERATION;
            check(until, cancel)?;
            let url = active.scope.route_navigation(url)?;
            let history = self.read_history(until, cancel).ok();
            let active = self.active.as_mut().ok_or(DriverError::Browser)?;
            let cdp = self.cdp.as_mut().ok_or(DriverError::Browser)?;
            let target = scoped::Target {
                session: &self.session,
                frame: &self.frame,
            };
            self.pending_form = None;
            let origin = same_origin.then(|| url.origin());
            let kept = self.current.take();
            let navigated = active.navigate(cdp, target, url, origin, until, cancel);
            let Some((url, status, loader)) = (match navigated {
                Ok(navigated) => navigated,
                Err(error) => {
                    self.semantic_refs.clear();
                    return Err(error);
                }
            }) else {
                // The server answered without content (HTTP 204/205): the document on screen stays,
                // with its status and the references it was published with (they must be read
                // again before they are used).
                if kept.is_none() {
                    // Nothing to keep (the first document of a session): the session cannot open.
                    warnings::set_reason(warnings::NO_CONTENT);
                    return Err(DriverError::Unsupported);
                }
                self.current = kept;
                self.semantic_refs.invalidate();
                return Ok(());
            };
            self.semantic_refs.clear();
            self.current = Some((url, status));
            self.settle_origin()?;
            self.remember_navigation(history, &loader, until, cancel);
            return Ok(());
        }
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let route = http::Route::parse(url)?;
        if !self
            .origin
            .as_ref()
            .is_some_and(|origin| origin.same_origin(&route))
        {
            return Err(DriverError::Denied);
        }
        if self.cdp.is_none() {
            return Err(DriverError::Browser);
        }
        // Rust is the sole network client. Chromium receives an already scoped document,
        // and all other browser requests are failed without reaching the network.
        let document = match http::fetch(&route, until, cancel) {
            Err(DriverError::Unsupported) if self.current.is_some() => {
                match warnings::take_failure_reason() {
                    Some(warnings::NO_CONTENT) => {
                        // Answered without content (HTTP 204/205): the document on screen stays. This
                        // session records no refusals, so the engine is told to add the notice.
                        warnings::note_no_content();
                        self.semantic_refs.invalidate();
                        return Ok(());
                    }
                    Some(reason) => warnings::set_reason(reason),
                    None => {}
                }
                return Err(DriverError::Unsupported);
            }
            other => other?,
        };
        check(until, cancel)?;
        let history = self.read_history(until, cancel).ok();
        let url = route.url.as_str();
        self.semantic_refs.clear();
        self.current = None;
        let loader = self.load(url, &document, until, cancel)?;
        self.current = Some((url.to_owned(), document.status));
        self.remember_navigation(history, &loader, until, cancel);
        Ok(())
    }

    fn load(
        &mut self,
        url: &str,
        document: &http::Document,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let cdp = self.cdp.as_mut().ok_or(DriverError::Browser)?;
        let session = Some(self.session.as_str());
        let navigation = cdp.send(
            "Page.navigate",
            json!({"url":url, "frameId":self.frame}),
            session,
        )?;
        let mut loader = None;
        let mut fulfill = None;
        let mut served = false;
        let mut loaded = BTreeSet::new();
        loop {
            let event = cdp.receive(until, cancel)?;
            let id = event["id"].as_u64();
            if id == Some(navigation) {
                let response = cdp::result(event)?;
                if response.get("errorText").is_some() || response["isDownload"] == true {
                    return Err(DriverError::Denied);
                }
                loader = Some(string(&response, "loaderId")?.to_owned());
            } else if id.is_some() && id == fulfill {
                cdp::result(event)?;
                served = true;
            } else if event["method"] == "Fetch.requestPaused" {
                let params = &event["params"];
                if fulfill.is_none()
                    && event["sessionId"] == self.session.as_str()
                    && params["frameId"] == self.frame.as_str()
                    && params["resourceType"] == "Document"
                    && params["request"]["url"] == url
                    && params["request"]["method"] == "GET"
                {
                    let request = string(params, "requestId")?;
                    fulfill = Some(scoped::history::fulfill_strict(
                        cdp,
                        &self.session,
                        request,
                        document,
                    )?);
                } else {
                    cdp.deny(&event)?;
                }
            } else if event["method"] == "Page.lifecycleEvent"
                && event["sessionId"] == self.session.as_str()
                && event["params"]["name"] == "load"
                && event["params"]["frameId"] == self.frame.as_str()
            {
                if loaded.len() >= 16 {
                    return Err(DriverError::Limit);
                }
                loaded.insert(string(&event["params"], "loaderId")?.to_owned());
            }
            if served && let Some(loader) = loader.as_ref().filter(|id| loaded.contains(*id)) {
                return Ok(loader.clone());
            }
        }
    }

    pub fn snapshot(&mut self) -> Result<Snapshot> {
        self.snapshot_with_cancel(&NO_CANCEL)
    }

    pub fn snapshot_with_cancel(&mut self, cancel: &AtomicBool) -> Result<Snapshot> {
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        let (url, status) = self.current.clone().ok_or(DriverError::Browser)?;
        let (loader, dom) = self.capture_live_dom(&url, true, until, cancel)?;
        let mut snapshot = snapshot::read(dom, &url, status)?;
        if self.live_dom_loader(&url, until, cancel)? != loader {
            return Err(DriverError::Stale);
        }
        snapshot.document_id = loader;
        check(until, cancel)?;
        Ok(snapshot)
    }

    fn capture_live_dom(
        &mut self,
        url: &str,
        settle: bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<(String, Value)> {
        let settle = settle && self.handoff.is_none();
        // Which link destinations the rows of this capture may name (see `semantic_url`).
        semantic_url::bind_reach(self.active.as_ref().map(|active| &active.scope));
        if let Some(active) = self
            .active
            .as_mut()
            .filter(|active| settle && active.javascript)
        {
            let cdp = self.cdp.as_mut().ok_or(DriverError::Browser)?;
            let target = scoped::Target {
                session: &self.session,
                frame: &self.frame,
            };
            active.settle(cdp, target, until, cancel)?;
        }
        let loader = self.live_dom_loader(url, until, cancel)?;
        let dom = self.command(
            "DOMSnapshot.captureSnapshot",
            json!({
                "computedStyles":["display","visibility","opacity","content-visibility","pointer-events","white-space"]
            }),
            until,
            cancel,
        )?;
        check(until, cancel)?;
        Ok((loader, dom))
    }

    fn live_dom_loader(
        &mut self,
        url: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        self.live_dom_loader_with_frames(url, true, until, cancel)
    }

    fn live_dom_loader_with_frames(
        &mut self,
        url: &str,
        allow_child_frames: bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let tree = self.command("Page.getFrameTree", json!({}), until, cancel)?;
        let tree = &tree["frameTree"];
        let frame = &tree["frame"];
        if frame["id"].as_str() != Some(self.frame.as_str())
            || frame["url"].as_str() != Some(url)
            || (!allow_child_frames
                && tree.get("childFrames").is_some_and(|children| {
                    children
                        .as_array()
                        .is_none_or(|children| !children.is_empty())
                }))
        {
            return Err(DriverError::Denied);
        }
        Ok(string(frame, "loaderId")?.to_owned())
    }

    fn command(
        &mut self,
        method: &str,
        params: Value,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Value> {
        let cdp = self.cdp.as_mut().ok_or(DriverError::Browser)?;
        if let Some(handoff) = self.handoff.as_mut() {
            let active = self.active.as_ref().ok_or(DriverError::Browser)?;
            let target = scoped::Target { session: &self.session, frame: &self.frame };
            return handoff.command(active, cdp, target, method, params, until, cancel);
        }
        if let Some(active) = self.active.as_mut() {
            let target = scoped::Target {
                session: &self.session,
                frame: &self.frame,
            };
            active.command(cdp, target, method, params, until, cancel)
        } else {
            cdp.command(method, params, Some(&self.session), until, cancel)
        }
    }

    pub fn close(&mut self) {
        self.current = None;
        self.pending_form = None;
        if let Some(active) = self.active.as_mut() {
            active.write = None;
        }
        self.semantic_refs.clear();
        self.history.clear();
        if let Some(cdp) = self.cdp.as_mut() {
            let _ = cdp.send("Browser.close", json!({}), None);
        }
        if let Some(mut child) = self.process.take() {
            process::shutdown(&mut child, Duration::from_millis(500));
        }
        self.cdp = None;
        self.blocked_proxy = None;
        self.profile = None;
    }
}

impl Drop for Chromium {
    fn drop(&mut self) {
        self.close();
    }
}

fn string<'value>(value: &'value Value, key: &str) -> Result<&'value str> {
    value[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or(DriverError::Browser)
}
