//! What one DOM interaction may set in motion, and what is kept of it for a decision.
//!
//! The request mediator (`scoped.rs`) refuses every write and, after the first interaction, every
//! new read of the page. This module adds the three ways an interaction is treated on top of that,
//! all of them fail closed:
//!
//! * **Captured interaction** (`*_observed_for_page_write`): a click, fill, check or select runs with
//!   the bounded capture window of `request_hold.rs` open. Exactly one same-origin write that the
//!   interaction's own dispatch sent (proved by the isolated script in the request's initiator stack)
//!   is paused and returned as a `PageWritePreview`. A second write, a write to another origin, an
//!   undescribable body or a write that a timer sends later is refused and nothing is held.
//! * **Held form submission**: when the session was opened with `open_scoped_holding_forms`, its
//!   documents may submit forms to their own origin (`allow-forms`, `form-action 'self'`), so a
//!   submit button can be clicked and the page's own handlers decide whether the form is submitted.
//!   A real submission is a main-frame `Document` write. It carries no initiator stack, so the proof
//!   is the form itself: the trusted isolated script reads, before the click, where the clicked
//!   button's form posts, and only a `Document` write to exactly that URL during the capture window
//!   is kept. The browser's own navigation is aborted at once (the document stays) and the exact
//!   bytes wait in the window like any other held write; after approval the driver sends them itself
//!   and reports the status. Any other `Document` write of such a session is aborted and reported.
//!   Submissions with a `formaction`/`formtarget` and multipart submissions stay refused.
//! * **Implicit submission** (`press_observed_for_page_write`, Enter in a text field of a form): the
//!   browser answers Enter with a click on the form's default button (the first submit button of the
//!   form in tree order; a form without one, a disabled one, one with form overrides, or an image
//!   button is refused before any key is sent). That button is a published control, so it is
//!   classified like a click on it, and the key guard (`drag_guard.js`) lets exactly that one click
//!   through, at that button, from this key press. The submission is then held like a clicked one.
//! * **Scripted submission**: a `<button type="button">` of a form whose click handler calls
//!   `form.submit()` or `form.requestSubmit()` is held only when the submission is proved to belong to
//!   the click: the browser's `Page.frameRequestedNavigation` for the form submission arrives before
//!   the answer to the click's own dispatch (a timer's submission never does), is the only one, goes
//!   to the destination the held request has, and the held bytes equal what the control's form
//!   encodes right after the dispatch. Anything else stays `request_not_approvable`.
//! * **GET forms** are navigations, not writes. A same-origin GET submission of the captured
//!   interaction (click on a submit button, Enter, or a proved scripted one) is aborted in the page and
//!   handed to the caller as `take_form_navigation`, which runs it as an ordinary navigation of the
//!   session under the navigation rules. Nothing is held; the data goes where a navigation to that
//!   address could already go.
//! * **Form GETs without holding** (`open_scoped_form_gets`, the standard tier): the same GET rule
//!   with no write ever held. A click on the submit button of a plain GET form opens the capture
//!   window (`plan_action`) and the proved submission is handed over by `take_form_navigation`;
//!   a same-origin POST form's button is clicked with nothing expected, so the attempt is aborted
//!   at the mediator and reported as a blocked write; a write that the capture window would hold
//!   is refused instead of previewed.
//! * **Contained interaction** (`click_observed_contained`): a control whose only risk is a
//!   Delete/Remove verb runs with the network closed. New reads were already closed by the mediator;
//!   in addition a navigation the control starts is aborted with the document left in place and
//!   reported as `contained_request_blocked`, until the next DOM interaction or navigation.
//!
//! A held write stays paused across later interactions that do not ask for a capture: the capture
//! window is only replaced by the next captured interaction, a navigation, the page giving the
//! request up, its 60 second lifetime, or `cancel_page_write`.

use std::cell::Cell;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::cdp::Cdp;
use crate::dom_interaction::{ControlAccess, Proof};
use crate::request_hold::PageWritePreview;
use crate::{BrowserLaunch, BrowserOptions, Chromium, DriverError as Error, OPERATION, Result};

/// Reads the form of a clicked button: `[kind, method, action]` for a plain form (a `submit` button
/// without form overrides, or a `button` that a script may use to submit its form), `null` for
/// anything else: other targets or methods, multipart, password or file fields in a GET form.
const SUBMIT_TARGET: &str = r#"function() {
    const read = (prototype, property, receiver) => Reflect.get(prototype, property, receiver);
    if (!(this instanceof HTMLButtonElement)) return null;
    const type = read(HTMLButtonElement.prototype, 'type', this);
    if (type !== 'submit' && type !== 'button') return null;
    const form = read(HTMLButtonElement.prototype, 'form', this);
    if (!(form instanceof HTMLFormElement)) return null;
    if (type === 'submit') {
        for (const name of ['formaction', 'formmethod', 'formenctype', 'formtarget']) {
            if (Element.prototype.getAttribute.call(this, name) !== null) return null;
        }
    }
    const target = read(HTMLFormElement.prototype, 'target', form);
    if (target !== '' && target !== '_self') return null;
    const method = read(HTMLFormElement.prototype, 'method', form);
    if (method !== 'post' && method !== 'get') return null;
    if (method === 'post' &&
        read(HTMLFormElement.prototype, 'enctype', form) !== 'application/x-www-form-urlencoded') return null;
    const members = read(HTMLFormElement.prototype, 'elements', form);
    const count = read(HTMLCollection.prototype, 'length', members);
    if (count > 4096) return null;
    for (let index = 0; index < count; index++) {
        const item = HTMLCollection.prototype.item.call(members, index);
        const kind = item instanceof HTMLInputElement ? read(HTMLInputElement.prototype, 'type', item) : '';
        if (kind === 'file' || method === 'get' && kind === 'password') return null;
    }
    const action = read(HTMLFormElement.prototype, 'action', form);
    return typeof action === 'string' && action.length <= 8192 ? [type, method, action] : null;
}"#;

/// The default button of the form of a text field: the first submit button in tree order, which the
/// browser clicks when Enter is pressed in the field. `null` for anything that is not a field of a form; a refusal
/// reason (a string) for a form that has no usable one.
const DEFAULT_SUBMITTER: &str = r#"function() {
    const read = (prototype, property, receiver) => Reflect.get(prototype, property, receiver);
    if (!(this instanceof HTMLInputElement)) return null;
    const form = read(HTMLInputElement.prototype, 'form', this);
    if (form === null) return null;
    const isSubmit = item => item instanceof HTMLButtonElement ? read(HTMLButtonElement.prototype, 'type', item) === 'submit' :
        item instanceof HTMLInputElement && read(HTMLInputElement.prototype, 'type', item) === 'submit';
    const members = read(HTMLFormElement.prototype, 'elements', form);
    const count = read(HTMLCollection.prototype, 'length', members);
    if (count > 4096) return 'large_form';
    let first = null;
    for (let index = 0; index < count && first === null; index++) {
        const item = HTMLCollection.prototype.item.call(members, index);
        if (isSubmit(item)) first = item;
    }
    for (const image of Document.prototype.querySelectorAll.call(document, 'input[type="image" i]')) {
        if (read(HTMLInputElement.prototype, 'form', image) === form) return 'image_button';
    }
    if (first === null) return 'no_default_button';
    if (Element.prototype.matches.call(first, ':disabled')) return 'disabled_default_button';
    for (const name of ['formaction', 'formmethod', 'formenctype', 'formtarget']) {
        if (Element.prototype.getAttribute.call(first, name) !== null) return 'form_override';
    }
    return first;
}"#;

/// What the form of a clicked button encodes right now as `application/x-www-form-urlencoded`
/// (newlines as CRLF), or `null` when it holds anything but text.
const SUBMIT_BODY: &str = r#"function() {
    const read = (prototype, property, receiver) => Reflect.get(prototype, property, receiver);
    if (!(this instanceof HTMLButtonElement)) return null;
    const form = read(HTMLButtonElement.prototype, 'form', this);
    if (!(form instanceof HTMLFormElement)) return null;
    const CR = String.fromCharCode(13), LF = String.fromCharCode(10);
    const crlf = text => text.split(CR + LF).join(LF).split(CR).join(LF).split(LF).join(CR + LF);
    const pairs = [];
    for (const [name, value] of new FormData(form)) {
        if (typeof value !== 'string' || pairs.length >= 1024) return null;
        pairs.push([crlf(name), crlf(value)]);
    }
    return new URLSearchParams(pairs).toString();
}"#;

thread_local! {
    static OPEN_HOLDING_FORMS: Cell<bool> = const { Cell::new(false) };
    static OPEN_FORM_GETS: Cell<bool> = const { Cell::new(false) };
    static PUBLISH_SUBMIT: Cell<bool> = const { Cell::new(false) };
}

/// Where the interaction that is being captured may submit a form.
#[derive(Clone, Debug)]
pub(crate) struct FormExpectation {
    /// The form's action, as the control's form reads it before the interaction.
    pub(crate) action: Url,
    pub(crate) get: bool,
    /// A button of type `button`: the submission is the page's own and has to be proved to belong
    /// to the click (see the module documentation).
    pub(crate) scripted: bool,
}

type Navigations = Vec<(bool, Url)>;

/// Per-session plan of the next DOM interaction and what the last one left in force.
#[derive(Default)]
pub(crate) struct Plan {
    capture_next: bool,
    contain_next: bool,
    contained: bool,
    form_holds: bool,
    /// A session that holds no writes (the standard tier): its documents may attempt a same-origin
    /// form submission, but only a plain GET one is ever carried out, as a navigation. A POST
    /// attempt is aborted at the mediator and reported as the blocked write it is.
    form_gets: bool,
    /// The submit button about to be clicked belongs to a form of the document's origin that this
    /// session will not send (a POST form): the click is made, and the submission is refused.
    submit_permitted: bool,
    form: Option<FormExpectation>,
    /// Form submissions the browser announced while the interaction's own dispatch ran, `Some` only
    /// during that dispatch.
    announcing: Option<Navigations>,
    announced: Navigations,
    /// What the control's form encoded right after the dispatch (scripted submissions only).
    body: Option<String>,
    /// The one GET form submission of the interaction, aborted in the page.
    navigation: Option<Url>,
    navigation_refused: bool,
    /// A GET form submission that was proved and waits for the caller to run it.
    ready: Option<Url>,
}

impl Plan {
    pub(crate) fn for_new_session() -> Self {
        Self {
            form_holds: OPEN_HOLDING_FORMS.with(Cell::get),
            form_gets: OPEN_FORM_GETS.with(Cell::get),
            ..Self::default()
        }
    }

    /// Takes the containment request of the interaction that is starting.
    pub(crate) fn begin_action(&mut self) -> bool {
        std::mem::take(&mut self.contain_next)
    }

    /// Called once every check has passed, right before the page sees the interaction. Returns
    /// whether its write is captured.
    pub(crate) fn commit_action(&mut self, hold: bool, contained: bool) -> bool {
        self.contained = contained;
        self.reset_form();
        self.ready = None;
        std::mem::take(&mut self.capture_next) || hold
    }

    fn clear_requests(&mut self) {
        self.capture_next = false;
        self.contain_next = false;
    }

    pub(crate) fn contained(&self) -> bool {
        self.contained
    }

    pub(crate) fn end_containment(&mut self) {
        self.contained = false;
        self.reset_form();
        self.ready = None;
    }

    /// Forgets what the interaction may submit (it is over, or it never ran).
    pub(crate) fn reset_form(&mut self) {
        self.form = None;
        self.submit_permitted = false;
        self.announcing = None;
        self.announced.clear();
        self.body = None;
        self.navigation = None;
        self.navigation_refused = false;
    }

    /// Whether documents of this session may attempt a same-origin form submission.
    #[cfg(test)]
    pub(crate) fn form_holds(&self) -> bool {
        self.form_holds
    }

    /// Whether documents of this session may attempt a same-origin form submission at all: to hold
    /// it (a holding tier) or to carry out a GET one as a navigation (every other tier that clicks).
    pub(crate) fn form_attempts(&self) -> bool {
        self.form_holds || self.form_gets
    }

    /// Whether this session holds no writes and only carries out plain GET form submissions.
    pub(crate) fn form_gets_only(&self) -> bool {
        self.form_gets && !self.form_holds
    }

    /// Whether a submit button may be clicked (its submission is held, run as a navigation, or refused).
    pub(crate) fn submit_click_permitted(&self) -> bool {
        self.form.is_some() || self.submit_permitted
    }

    /// Where the interaction that is being captured may submit a form by POST.
    pub(crate) fn form_target(&self) -> Option<&Url> {
        self.form.as_ref().filter(|form| !form.get).map(|form| &form.action)
    }

    /// Whether the interaction that is being captured may submit a form at all.
    #[cfg(test)]
    pub(crate) fn form_expected(&self) -> bool {
        self.form.is_some()
    }

    /// Whether the interaction that is being captured may make a submission only a script makes.
    pub(crate) fn scripted_form(&self) -> bool {
        self.form.as_ref().is_some_and(|form| form.scripted)
    }

    /// Whether the interaction that is being captured may make a GET form submission.
    pub(crate) fn expects_form_get(&self) -> bool {
        self.form.as_ref().is_some_and(|form| form.get)
    }

    fn open_announcements(&mut self) {
        self.announcing = Some(Vec::new());
        self.announced.clear();
    }

    fn close_announcements(&mut self) {
        if let Some(seen) = self.announcing.take() {
            self.announced = seen;
        }
    }

    /// Notes a form submission the browser announces while the interaction's dispatch runs. Events
    /// that come before the answer to that dispatch were caused by it; later ones were not.
    pub(crate) fn observe_navigation(&mut self, event: &Value, target: crate::scoped::Target<'_>) {
        let Some(seen) = self.announcing.as_mut() else {
            return;
        };
        let params = &event["params"];
        if event["method"] != "Page.frameRequestedNavigation"
            || event["sessionId"] != target.session
            || params["frameId"] != target.frame
        {
            return;
        }
        let get = match params["reason"].as_str() {
            Some("formSubmissionGet") => true,
            Some("formSubmissionPost") => false,
            _ => return,
        };
        let Some(url) = params["url"].as_str().and_then(|raw| Url::parse(raw).ok()) else {
            return;
        };
        if seen.len() < 4 {
            seen.push((get, url));
        }
    }

    /// Accepts the GET form submission the page attempts if it is the one the interaction may make:
    /// the form's own address (the browser builds the query), in the document's origin, once.
    pub(crate) fn accept_form_get(
        &mut self,
        raw: Option<&str>,
        scope: &crate::scope::Scope,
        document: &Url,
    ) -> bool {
        let Some(form) = self.form.as_ref().filter(|form| form.get) else {
            return false;
        };
        let url = raw.and_then(|raw| scope.route(raw, true).ok()).filter(|url| {
            url.origin() == document.origin()
                && url.origin() == form.action.origin()
                && url.path() == form.action.path()
        });
        match url {
            Some(url) if self.navigation.is_none() && !self.navigation_refused => {
                self.navigation = Some(url);
                true
            }
            _ => {
                self.navigation_refused = true;
                false
            }
        }
    }

    /// Whether a scripted submission is the click's own: exactly one announcement, of the right
    /// kind, to the address the browser then requested, and the bytes it sends are what the form
    /// encoded right after the dispatch.
    fn scripted_proof(
        &self,
        form: &FormExpectation,
        held: Option<&(Url, Vec<u8>)>,
        navigation: Option<&Url>,
    ) -> bool {
        let [(get, announced)] = self.announced.as_slice() else {
            return false;
        };
        let Some(expected) = self.body.as_deref() else {
            return false;
        };
        let bare = |url: &Url| {
            let mut url = url.clone();
            url.set_fragment(None);
            url
        };
        if *get != form.get {
            return false;
        }
        if form.get {
            navigation.is_some_and(|url| {
                bare(url) == bare(announced) && url.query().unwrap_or_default() == expected
            })
        } else {
            held.is_some_and(|(destination, body)| {
                bare(destination) == bare(announced) && body.as_slice() == expected.as_bytes()
            })
        }
    }
}

impl crate::scoped::Active {
    /// Called after an interaction's capture window settled: whether the write it holds may be
    /// sealed. A submission that the interaction may not make, a second one, or a scripted one that
    /// cannot be proved is refused and reported. A proved GET submission waits in `ready`.
    pub(crate) fn judge_submission(&mut self) -> bool {
        let held = self
            .write
            .as_ref()
            .and_then(crate::request_hold::Window::held_submission);
        let navigation = self.hold.navigation.take();
        let refused = std::mem::take(&mut self.hold.navigation_refused);
        let Some(form) = self.hold.form.take() else {
            return true;
        };
        let attempted = held.is_some() || navigation.is_some() || refused;
        let mut sound = !refused && !(held.is_some() && navigation.is_some());
        if sound && form.scripted && attempted {
            sound = self
                .hold
                .scripted_proof(&form, held.as_ref(), navigation.as_ref());
        }
        if !sound && attempted {
            let document = self.write.as_ref().map(|window| window.document.to_string());
            self.ledger.record(
                crate::warnings::REQUEST_NOT_APPROVABLE,
                document.as_deref(),
                "document",
                if form.get { "GET" } else { "POST" },
            );
        }
        self.hold.announced.clear();
        self.hold.body = None;
        self.hold.ready = if sound { navigation } else { None };
        sound
    }
}

/// Ends a paused request without replacing the document: a refused main-frame navigation that fails
/// with any other reason is replaced by the browser's error page.
pub(crate) fn abort(cdp: &mut Cdp, event: &Value) -> Result<()> {
    let session = event["sessionId"].as_str().ok_or(Error::Browser)?;
    let id = event["params"]["requestId"].as_str().ok_or(Error::Browser)?;
    cdp.send(
        "Fetch.failRequest",
        json!({"requestId":id,"errorReason":"Aborted"}),
        Some(session),
    )?;
    Ok(())
}

/// Lets a document that holds form submissions attempt them: the attempt reaches the mediator,
/// which never forwards it. Sessions without scripts keep the closed sandbox.
pub(crate) fn allow_form_attempts(headers: &mut [Value]) {
    for header in headers {
        if header["name"] != "Content-Security-Policy" {
            continue;
        }
        let Some(policy) = header["value"].as_str() else {
            continue;
        };
        if let Some(rest) = policy.strip_prefix("sandbox allow-scripts allow-same-origin;") {
            let rest = rest.replace("form-action 'none'", "form-action 'self'");
            header["value"] = json!(format!(
                "sandbox allow-scripts allow-same-origin allow-forms;{rest}"
            ));
        }
    }
}

/// Publishes submit buttons as clickable while a holding session collects its controls.
pub(crate) struct PublishSubmit(bool);

impl PublishSubmit {
    pub(crate) fn scope(enabled: bool) -> Self {
        Self(PUBLISH_SUBMIT.with(|flag| flag.replace(enabled)))
    }
}

impl Drop for PublishSubmit {
    fn drop(&mut self) {
        PUBLISH_SUBMIT.with(|flag| flag.set(self.0));
    }
}

/// Whether a `<button>` with this `type` attribute is published as clickable.
pub(crate) fn clickable_button(kind: Option<&str>) -> bool {
    let submit = PUBLISH_SUBMIT.with(Cell::get);
    match kind {
        Some(kind) if kind.eq_ignore_ascii_case("button") => true,
        Some(kind) => submit && kind.eq_ignore_ascii_case("submit"),
        None => submit,
    }
}

impl Chromium {
    /// Opens a scoped session whose documents may attempt same-origin form submissions, so that a
    /// submission a click causes can be held for approval. Nothing a form sends leaves without
    /// `submit_page_write_with_guard`.
    pub fn open_scoped_holding_forms(
        executable: &std::path::Path,
        url: &str,
        options: &BrowserOptions,
        launch: BrowserLaunch,
        handoff_capable: bool,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                OPEN_HOLDING_FORMS.with(|flag| flag.set(false));
            }
        }
        OPEN_HOLDING_FORMS.with(|flag| flag.set(options.javascript));
        let _reset = Reset;
        if handoff_capable {
            Self::open_scoped_for_handoff(executable, url, options, launch, cancel)
        } else {
            Self::open_scoped_with_launch(executable, url, options, launch, cancel)
        }
    }

    /// Opens a scoped session that holds no writes but lets a click or Enter submit a plain
    /// same-origin GET form: the submission is a navigation, handed over by `take_form_navigation`
    /// and run by the caller under the navigation rules. A POST submission is aborted and reported
    /// as the blocked write it is; nothing a form sends leaves.
    pub fn open_scoped_form_gets(
        executable: &std::path::Path,
        url: &str,
        options: &BrowserOptions,
        launch: BrowserLaunch,
        handoff_capable: bool,
        cancel: &AtomicBool,
    ) -> Result<Self> {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                OPEN_FORM_GETS.with(|flag| flag.set(false));
            }
        }
        OPEN_FORM_GETS.with(|flag| flag.set(options.javascript));
        let _reset = Reset;
        if handoff_capable {
            Self::open_scoped_for_handoff(executable, url, options, launch, cancel)
        } else {
            Self::open_scoped_with_launch(executable, url, options, launch, cancel)
        }
    }

    /// Identifies a published control across observations of one document, without touching the page.
    pub fn control_identity(&self, reference: &str) -> Option<[u8; 32]> {
        let (loader, node) = self.published_node(reference)?;
        let mut hash = Sha256::new();
        hash.update((loader.len() as u64).to_be_bytes());
        hash.update(loader.as_bytes());
        hash.update(node.to_be_bytes());
        Some(hash.finalize().into())
    }

    /// Whether the write with this binding is still paused, waiting for its decision.
    pub fn holds_page_write(&self, binding: &[u8; 32]) -> bool {
        self.active
            .as_ref()
            .and_then(|active| active.write.as_ref())
            .is_some_and(|watch| watch.holds(binding))
    }

    /// Fill, and capture the one same-origin write the page's own input handler sends.
    pub fn fill_observed_for_page_write(
        &mut self,
        reference: &str,
        text: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<Option<PageWritePreview>> {
        self.captured(cancel, |browser| {
            browser.fill_observed_with_policy_guard(reference, text, cancel, allow, can_apply)
        })
    }

    /// Check or uncheck, and capture the one same-origin write the page's change handler sends.
    pub fn check_observed_for_page_write(
        &mut self,
        reference: &str,
        checked: bool,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<Option<PageWritePreview>> {
        self.captured(cancel, |browser| {
            browser.check_observed_with_guard(reference, checked, cancel, allow, can_apply)
        })
    }

    /// Select, and capture the one same-origin write the page's change handler sends.
    pub fn select_observed_for_page_write(
        &mut self,
        reference: &str,
        value: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
    ) -> Result<Option<PageWritePreview>> {
        self.captured(cancel, |browser| {
            browser.select_observed_with_guard(reference, value, cancel, allow, can_apply)
        })
    }

    /// Click a control with the network closed: new reads and writes are refused as for any
    /// interaction, and a navigation it starts is aborted with the document left in place. With
    /// `hold`, the one same-origin write its dispatch sends is captured instead of refused.
    pub fn click_observed_contained(
        &mut self,
        reference: &str,
        cancel: &AtomicBool,
        allow: &impl Fn(ControlAccess<'_>) -> bool,
        can_apply: &impl Fn() -> bool,
        hold: bool,
    ) -> Result<Option<PageWritePreview>> {
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        if active.trusted_click {
            // A trusted pointer click cannot be bound to the containment of one dispatch.
            return Err(Error::Unsupported);
        }
        active.hold.contain_next = true;
        let result = if hold {
            self.click_observed_for_page_write(reference, cancel, allow, can_apply)
        } else {
            self.click_observed_with_policy_guard(reference, cancel, allow, can_apply)
                .and_then(|()| self.settle_action(cancel))
                .map(|()| None)
        };
        if let Some(active) = self.active.as_mut() {
            active.hold.clear_requests();
        }
        result
    }

    fn captured(
        &mut self,
        cancel: &AtomicBool,
        interact: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<Option<PageWritePreview>> {
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        if active.write.is_some() {
            // The caller decides what happens to an earlier hold before it asks for another capture.
            return Err(Error::Unsupported);
        }
        active.hold.capture_next = true;
        let result = interact(self);
        let unused = self.active.as_mut().is_some_and(|active| {
            let unused = active.hold.capture_next;
            active.hold.clear_requests();
            unused
        });
        if let Err(error) = result {
            self.cancel_page_write();
            self.forget_form();
            return Err(error);
        }
        if unused {
            // The interaction took a path that never reached the capture: nothing was recorded.
            return Ok(None);
        }
        self.finish_page_write_capture(cancel).map_err(|_| {
            self.close();
            Error::InteractionUncertain
        })
    }

    /// Serves what the page requests right after an interaction, so that its refusals belong to it.
    fn settle_action(&mut self, cancel: &AtomicBool) -> Result<()> {
        let target = crate::scoped::Target {
            session: &self.session,
            frame: &self.frame,
        };
        let cdp = self.cdp.as_mut().ok_or(Error::Browser)?;
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        active
            .settle(cdp, target, Instant::now() + OPERATION, cancel)
            .map_err(|_| Error::InteractionUncertain)
    }

    /// Decides, right before dispatch, whether the interaction is captured, and for a captured click
    /// of a holding session reads where the clicked button's form submits.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_action(
        &mut self,
        proof: &Proof,
        context: i64,
        click: bool,
        hold: bool,
        contained: bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<bool> {
        let active = self.active.as_mut().ok_or(Error::Unsupported)?;
        let capture = active.hold.commit_action(hold, contained);
        let holding = capture && active.hold.form_holds;
        // A session that holds nothing reads the form of every click that may be contained or not:
        // only a plain GET form is then captured (as the navigation it is).
        let gets = active.hold.form_gets && !active.hold.form_holds && !contained;
        if !(click && (holding || gets)) || proof.frame.is_some() {
            return Ok(capture);
        }
        let object = self.resolve_interaction_node(proof.node, context, until, cancel)?;
        let form = self.read_form_expectation(&object, &proof.url, until, cancel)?;
        let Some(active) = self.active.as_mut() else {
            return Ok(capture);
        };
        if holding {
            active.hold.form = form;
            return Ok(capture);
        }
        match form {
            // A plain GET form: its one submission is accepted as a navigation of this click.
            Some(form) if form.get && !form.scripted => {
                active.hold.form = Some(form);
                Ok(true)
            }
            // Another same-origin form (POST): the click is made and the submission is refused.
            Some(_) => {
                active.hold.submit_permitted = true;
                Ok(capture)
            }
            None => Ok(capture),
        }
    }

    /// Where the form of this button submits, if it is a plain form of the document's origin.
    pub(crate) fn read_form_expectation(
        &mut self,
        object: &str,
        document: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<FormExpectation>> {
        let read = self.command(
            "Runtime.callFunctionOn",
            json!({"functionDeclaration":SUBMIT_TARGET,"objectId":object,"silent":true,"returnByValue":true}),
            until,
            cancel,
        )?;
        if read.get("exceptionDetails").is_some() {
            return Err(Error::Stale);
        }
        let document = Url::parse(document).map_err(|_| Error::Stale)?;
        let value = &read["result"]["value"];
        let (Some(kind), Some(method), Some(action)) =
            (value[0].as_str(), value[1].as_str(), value[2].as_str())
        else {
            return Ok(None);
        };
        Ok(Url::parse(action)
            .ok()
            .filter(|url| url.origin() == document.origin())
            .map(|action| FormExpectation {
                action,
                get: method == "get",
                scripted: kind == "button",
            }))
    }

    /// Opens the window in which the browser's announcements of form submissions are the dispatch's.
    pub(crate) fn begin_dispatch_announcements(&mut self) {
        if let Some(active) = self.active.as_mut()
            && active.hold.scripted_form()
        {
            active.hold.open_announcements();
        }
    }

    /// Closes it when the dispatch has answered, and for a scripted submission reads what the
    /// clicked button's form encodes now.
    pub(crate) fn end_dispatch_announcements(
        &mut self,
        object: &str,
        until: Instant,
        cancel: &AtomicBool,
    ) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.hold.announcing.is_none() {
            return;
        }
        active.hold.close_announcements();
        let body = self
            .command(
                "Runtime.callFunctionOn",
                json!({"functionDeclaration":SUBMIT_BODY,"objectId":object,"silent":true,"returnByValue":true}),
                until,
                cancel,
            )
            .ok()
            .and_then(|read| read["result"]["value"].as_str().map(str::to_owned));
        if let Some(active) = self.active.as_mut() {
            active.hold.body = body;
        }
    }

    /// The GET form submission of the interaction that was captured last, proved and aborted in the
    /// page, if there was one. The caller runs it as a navigation under the navigation rules.
    pub fn take_form_navigation(&mut self) -> Option<Url> {
        self.active.as_mut()?.hold.ready.take()
    }
}

/// The arguments that let the interaction script click a submit button, after its fixed thirteen.
pub(crate) fn permit_submit_click(arguments: &mut Vec<Value>) {
    pad_arguments(arguments);
    arguments.push(json!({"value":true}));
}

/// The arguments that name the default button of a form to the key press script (the fifteenth).
pub(crate) fn pass_submit_button(arguments: &mut Vec<Value>, button: &str) {
    pad_arguments(arguments);
    arguments.extend([json!({"value":false}), json!({"objectId":button})]);
}

fn pad_arguments(arguments: &mut Vec<Value>) {
    while arguments.len() < 13 {
        arguments.push(json!({"value": if arguments.len() == 12 { json!(false) } else { Value::Null }}));
    }
}

/// The button the browser clicks for Enter in a text field, and where its form submits.
pub(crate) struct ImplicitSubmit {
    pub(crate) button: String,
    pub(crate) form: FormExpectation,
}

impl Chromium {
    /// For Enter in a text field of a form: finds the form's default button, has the caller's policy
    /// judge it like a click on it, and reads where its form submits. `None` for a field outside a
    /// form (it is an ordinary key press). Everything that is not provably an ordinary implicit
    /// submission is refused before a key is sent.
    pub(crate) fn implicit_submission(
        &mut self,
        proof: &Proof,
        context: i64,
        allow: &impl Fn(ControlAccess<'_>, Option<&Url>) -> bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<ImplicitSubmit>> {
        if proof.frame.is_some() {
            return Err(Error::Denied);
        }
        let field = self.resolve_interaction_node(proof.node, context, until, cancel)?;
        let found = self.command(
            "Runtime.callFunctionOn",
            json!({"functionDeclaration":DEFAULT_SUBMITTER,"objectId":field,"silent":true,
                "returnByValue":false,"objectGroup":crate::dom_interaction::OBJECT_GROUP}),
            until,
            cancel,
        )?;
        if found.get("exceptionDetails").is_some() {
            return Err(Error::Stale);
        }
        let result = &found["result"];
        match result["subtype"].as_str() {
            Some("null") => return Ok(None),
            Some("node") => {}
            _ => return Err(Error::Denied),
        }
        let found = result["objectId"].as_str().ok_or(Error::Stale)?.to_owned();
        let described = self.command("DOM.describeNode", json!({"objectId":found}), until, cancel)?;
        let node = described["node"]["backendNodeId"]
            .as_u64()
            .and_then(|id| u32::try_from(id).ok())
            .ok_or(Error::Stale)?;
        // The default button is a published control of this document, or the press is not made.
        let reference = self.published_reference_for_node(node).ok_or(Error::Denied)?;
        let control = self.published_interaction(&reference, crate::dom_interaction::Kind::Click, until, cancel)?;
        if control.loader != proof.loader || control.url != proof.url || control.frame.is_some() {
            return Err(Error::Stale);
        }
        if !allow(control.access(None), None) {
            return Err(Error::Denied);
        }
        // Publishing refreshed the page's objects: the button is resolved again for its use.
        let button = self.resolve_interaction_node(node, context, until, cancel)?;
        let form = self
            .read_form_expectation(&button, &proof.url, until, cancel)?
            .filter(|form| !form.scripted)
            .ok_or(Error::Denied)?;
        Ok(Some(ImplicitSubmit { button, form }))
    }

    /// Opens the capture window of a key press that may submit its form.
    pub(crate) fn begin_press_capture(
        &mut self,
        proof: &Proof,
        form: FormExpectation,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        self.cancel_page_write();
        self.start_page_write_capture(&proof.url, &proof.loader, String::new(), until, cancel)?;
        self.active.as_mut().ok_or(Error::Unsupported)?.hold.form = Some(form);
        Ok(())
    }

    /// Forgets what the failed interaction might have submitted.
    pub(crate) fn forget_form(&mut self) {
        if let Some(active) = self.active.as_mut() {
            active.hold.reset_form();
        }
    }

    /// Whether this session lets a key press submit its form (and holds nothing else).
    pub(crate) fn holds_forms_for_press(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.hold.form_attempts() && active.write.is_none())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scope::Scope;

    #[test]
    fn a_plan_keeps_requests_for_one_action_and_containment_until_the_next() {
        let mut plan = Plan {
            capture_next: true,
            contain_next: true,
            ..Plan::default()
        };
        let contained = plan.begin_action();
        assert!(contained);
        assert!(plan.commit_action(false, contained));
        assert!(plan.contained());
        // The next interaction asked for neither: it is not captured and ends the containment.
        let contained = plan.begin_action();
        assert!(!contained);
        assert!(!plan.commit_action(false, contained));
        assert!(!plan.contained());
        // A request the interaction never consumed (it failed before dispatch) does not leak.
        plan.capture_next = true;
        plan.contain_next = true;
        plan.clear_requests();
        assert!(!plan.begin_action());
        assert!(!plan.commit_action(false, false));
        // A navigation ends containment and forgets the form target.
        plan.contained = true;
        plan.form = Some(FormExpectation {
            action: Url::parse("https://example.com/save").unwrap(),
            get: false,
            scripted: false,
        });
        assert!(plan.form_target().is_some() && plan.form_expected());
        plan.end_containment();
        assert!(!plan.contained() && plan.form_target().is_none() && !plan.form_expected());
    }

    #[test]
    fn a_session_that_holds_nothing_attempts_forms_only_to_navigate() {
        let mut plan = Plan { form_gets: true, ..Plan::default() };
        assert!(plan.form_attempts() && plan.form_gets_only() && !plan.form_holds());
        assert!(!plan.submit_click_permitted());
        // A same-origin POST form: the click is made, nothing is expected to be held.
        plan.submit_permitted = true;
        assert!(plan.submit_click_permitted() && !plan.form_expected() && plan.form_target().is_none());
        plan.reset_form();
        assert!(!plan.submit_click_permitted());
        // A plain GET form is expected as the navigation it is.
        plan.form = Some(expectation(true, false));
        assert!(plan.submit_click_permitted() && plan.expects_form_get());
        let holding = Plan { form_holds: true, ..Plan::default() };
        assert!(holding.form_attempts() && !holding.form_gets_only());
        assert!(!Plan::default().form_attempts());
    }

    fn expectation(get: bool, scripted: bool) -> FormExpectation {
        FormExpectation {
            action: Url::parse("https://example.com/save").unwrap(),
            get,
            scripted,
        }
    }

    fn announced(plan: &mut Plan, reason: &str, url: &str, session: &str, frame: &str) {
        let event = json!({"method":"Page.frameRequestedNavigation","sessionId":session,
            "params":{"frameId":frame,"reason":reason,"url":url,"disposition":"currentTab"}});
        plan.observe_navigation(&event, crate::scoped::Target { session: "session", frame: "frame" });
    }

    #[test]
    fn a_scripted_submission_needs_one_announcement_of_the_dispatch_and_the_same_bytes() {
        let held = (Url::parse("https://example.com/save").unwrap(), b"a=b&c=d".to_vec());
        let form = expectation(false, true);
        let mut plan = Plan { body: Some("a=b&c=d".into()), ..Plan::default() };
        // Nothing is announced outside the dispatch's own window.
        announced(&mut plan, "formSubmissionPost", "https://example.com/save", "session", "frame");
        plan.open_announcements();
        // Another frame or session, a script navigation and a link are not form submissions.
        announced(&mut plan, "formSubmissionPost", "https://example.com/save", "other", "frame");
        announced(&mut plan, "formSubmissionPost", "https://example.com/save", "session", "other");
        announced(&mut plan, "scriptInitiated", "https://example.com/save", "session", "frame");
        announced(&mut plan, "anchorClick", "https://example.com/save", "session", "frame");
        plan.close_announcements();
        assert!(!plan.scripted_proof(&form, Some(&held), None), "an unannounced submission is not the click's");

        plan.open_announcements();
        announced(&mut plan, "formSubmissionPost", "https://example.com/save", "session", "frame");
        plan.close_announcements();
        assert!(plan.scripted_proof(&form, Some(&held), None));
        // Events after the dispatch answered are not recorded.
        announced(&mut plan, "formSubmissionPost", "https://example.com/save", "session", "frame");
        assert!(plan.scripted_proof(&form, Some(&held), None));
        // Another destination, other bytes, another kind, no bytes of the form, or two announcements.
        let elsewhere = (Url::parse("https://example.com/other").unwrap(), held.1.clone());
        assert!(!plan.scripted_proof(&form, Some(&elsewhere), None));
        let changed = (held.0.clone(), b"a=b&c=e".to_vec());
        assert!(!plan.scripted_proof(&form, Some(&changed), None));
        assert!(!plan.scripted_proof(&expectation(true, true), Some(&held), None));
        assert!(!Plan { body: None, announced: plan.announced.clone(), ..Plan::default() }
            .scripted_proof(&form, Some(&held), None));
        plan.announced.push((false, Url::parse("https://example.com/save").unwrap()));
        assert!(!plan.scripted_proof(&form, Some(&held), None));
    }

    #[test]
    fn a_scripted_get_submission_needs_the_query_the_form_encodes() {
        let mut plan = Plan { body: Some("q=a+b".into()), ..Plan::default() };
        let form = expectation(true, true);
        plan.open_announcements();
        announced(&mut plan, "formSubmissionGet", "https://example.com/save?q=a+b", "session", "frame");
        plan.close_announcements();
        let same = Url::parse("https://example.com/save?q=a+b").unwrap();
        assert!(plan.scripted_proof(&form, None, Some(&same)));
        assert!(!plan.scripted_proof(&form, None, Some(&Url::parse("https://example.com/save?q=a").unwrap())));
        assert!(!plan.scripted_proof(&form, None, None));
    }

    #[test]
    fn only_the_forms_own_get_address_in_the_documents_origin_is_a_navigation_of_the_interaction() {
        let scope = Scope::new(&BrowserOptions {
            allowed_origins: vec!["https://example.com".into(), "https://other.example".into()],
            ..Default::default()
        })
        .unwrap();
        let document = Url::parse("https://example.com/page").unwrap();
        let mut none = Plan::default();
        assert!(!none.accept_form_get(Some("https://example.com/save?q=1"), &scope, &document));
        let mut plan = Plan { form: Some(expectation(true, false)), ..Plan::default() };
        assert!(plan.expects_form_get() && plan.form_target().is_none());
        // The query is the browser's; the path is the form's. Another path, another origin: refused.
        assert!(!plan.accept_form_get(Some("https://example.com/elsewhere?q=1"), &scope, &document));
        assert!(plan.navigation.is_none() && plan.navigation_refused);
        let mut plan = Plan { form: Some(expectation(true, false)), ..Plan::default() };
        assert!(!plan.accept_form_get(Some("https://other.example/save?q=1"), &scope, &document));
        let mut plan = Plan { form: Some(expectation(true, false)), ..Plan::default() };
        assert!(plan.accept_form_get(Some("https://example.com/save?q=1"), &scope, &document));
        assert_eq!(plan.navigation.as_ref().map(Url::as_str), Some("https://example.com/save?q=1"));
        // A second one is ambiguous: both are refused.
        assert!(!plan.accept_form_get(Some("https://example.com/save?q=2"), &scope, &document));
        assert!(plan.navigation_refused);
        // A POST expectation accepts no GET.
        let mut post = Plan { form: Some(expectation(false, false)), ..Plan::default() };
        assert!(!post.accept_form_get(Some("https://example.com/save"), &scope, &document));
    }

    #[test]
    fn form_attempts_are_allowed_only_in_a_scripted_sandbox() {
        let scripted = "sandbox allow-scripts allow-same-origin; frame-src 'none'; object-src 'none'; worker-src 'none'; form-action 'none'";
        let mut headers = vec![
            json!({"name":"Content-Security-Policy","value":"default-src 'self'"}),
            json!({"name":"Content-Security-Policy","value":scripted}),
            json!({"name":"Content-Security-Policy","value":"sandbox; script-src 'none'; frame-src 'none'; form-action 'none'"}),
        ];
        allow_form_attempts(&mut headers);
        assert_eq!(headers[0]["value"], "default-src 'self'");
        assert_eq!(
            headers[1]["value"],
            "sandbox allow-scripts allow-same-origin allow-forms; frame-src 'none'; object-src 'none'; worker-src 'none'; form-action 'self'"
        );
        assert_eq!(
            headers[2]["value"],
            "sandbox; script-src 'none'; frame-src 'none'; form-action 'none'"
        );
    }

    #[test]
    fn submit_buttons_are_published_only_inside_a_holding_scope() {
        assert!(clickable_button(Some("button")) && clickable_button(Some("BUTTON")));
        assert!(!clickable_button(Some("submit")) && !clickable_button(None));
        {
            let _scope = PublishSubmit::scope(true);
            assert!(clickable_button(Some("Submit")) && clickable_button(None));
            assert!(!clickable_button(Some("reset")));
        }
        assert!(!clickable_button(Some("submit")) && !clickable_button(None));
    }

    #[test]
    fn the_submit_permit_is_the_fourteenth_argument() {
        let mut arguments = vec![json!({"value":1}); 10];
        permit_submit_click(&mut arguments);
        assert_eq!(arguments.len(), 14);
        assert_eq!(arguments[10], json!({"value":null}));
        assert_eq!(arguments[12], json!({"value":false}));
        assert_eq!(arguments[13], json!({"value":true}));
        let mut guarded = vec![json!({"value":1}); 13];
        permit_submit_click(&mut guarded);
        assert_eq!(guarded.len(), 14);
        // The default button of a key press follows the (unset) submit permit.
        let mut press = vec![json!({"value":1}); 10];
        pass_submit_button(&mut press, "button-1");
        assert_eq!(press.len(), 15);
        assert_eq!(press[13], json!({"value":false}));
        assert_eq!(press[14], json!({"objectId":"button-1"}));
    }
}
