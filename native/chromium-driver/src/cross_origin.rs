//! A session's move to another origin by a top-level navigation.
//!
//! A scoped session is bound to one document origin: its documents, its subresource rules, the one
//! held write of an action and everything the agent is told are judged against that origin. With a
//! navigation reach (`BrowserLaunch::navigation_origins`, `any_navigation_origin`,
//! `direct_navigation`) a top-level navigation may move that binding. The rules:
//!
//! * **Who may leave.** Only a navigation the driver itself runs: `navigate`, a followed link
//!   (`navigate_target_with_guard`), `back_with_guard`, and the redirect chain of the first two. A
//!   navigation the page starts, a clicked link (`click_restricted_link_with_guard`), a key press
//!   and a history traversal's own redirect stay where they were: same origin, exact URL.
//! * **Where to.** A redirect hop may lead to an origin of the reach (listed, or any with
//!   `any_navigation_origin`) or to an origin the session was bound to before. A navigation the
//!   agent asks for may open an origin of the reach only with `direct_navigation`; without it, it
//!   may only return to an origin the session was bound to before (the rule of the previous
//!   server: a redirect may take a sign-in through a granted identity provider and back, a link
//!   or `navigate` cannot open a new origin by itself). Every hop is admitted on its own, with the
//!   address class of the launch (loopback only as an allowed literal, private ranges only with
//!   the private-network grant, never link-local or reserved ranges), never from `https` to
//!   `http`, and at most five redirects per navigation.
//! * **When the binding moves.** In the mediator, at the moment the final document of the chain
//!   has been fetched and accepted, and before its first byte is handed to Chromium
//!   (`Active::leave_origin`). The mediator is the only reader of the browser's events and serves
//!   them one at a time, so there is no request that sees a half-moved binding. From that moment
//!   documents, subresources and writes are judged by the new origin alone; the origin the
//!   session left is not a document origin any more (it stays reachable for a return).
//! * **What ends with the old origin.** The held write of the session is given up (never released
//!   to either origin), containment and the form target are forgotten, the published element
//!   references and the prepared form are dropped, gesture proofs are forgotten, the browser's
//!   cookie jar is emptied (a normal session keeps no cookies anyway; this also removes what a
//!   script of the old document stored), and the legacy selector allowlist is replaced by one that
//!   denies every element action until the caller binds the allowlist of the new origin with
//!   `rebind_selector_controls`. `take_origin_change` reports the move once.
//! * **Late requests of the document that is leaving.** Until Chromium commits the new document a
//!   script of the old one may still ask for something. Such a request is judged by the new
//!   binding: it is never a write (no hold is open and background writes are refused), it carries
//!   no credentials, and Chromium applies its cross-origin read rules to the answer. Requests to
//!   the old origin are refused and reported by origin.
//! * **Who never leaves.** A session launched with trusted pointer input, HTML5 drag,
//!   compatibility hover/press or a manual handoff carries privileges, injected scripts or cookies
//!   that belong to its origin. Such a session gets no reach, whatever the launch asked for, and
//!   behaves as before. The unscoped strict session is bound to its origin by construction.
//! * **What is reported.** A refused hop is recorded as `redirect_origin_not_allowed` with the
//!   origin of the refused destination, never its path or query, and the failing navigation
//!   carries the same reason and origin (`take_refused_redirect_origin`); a followed chain reports
//!   nothing but the final document's URL through the usual observation.

use std::cell::RefCell;

use crate::dom_interaction::SelectorRule;
use crate::{Chromium, DriverError as Error, Result, http, scope, scoped};

thread_local! {
    static REFUSED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// A navigation on this thread is failing because its redirect led to `destination`, which the
/// session may not open. The failure's reason is set, and the origin of the destination (never
/// its path or query) is kept for the caller to report.
pub(crate) fn note_refused_redirect(destination: &str) {
    crate::warnings::set_reason(crate::warnings::REDIRECT_ORIGIN_NOT_ALLOWED);
    REFUSED.with(|slot| *slot.borrow_mut() = crate::warnings::origin_of(destination));
}

/// The origin a navigation that failed with the reason `redirect_origin_not_allowed` on this
/// thread was redirected to, taken once.
pub fn take_refused_redirect_origin() -> Option<String> {
    REFUSED.with(|slot| slot.borrow_mut().take())
}

impl Chromium {
    /// The origin of the document this session shows, as `scheme://host[:port]`.
    pub fn document_origin(&self) -> Option<String> {
        let (url, _) = self.current.as_ref()?;
        scope::parse(url).ok().map(|url| scope::origin(&url))
    }

    /// The address of the document this session shows.
    pub fn document_url(&self) -> Option<&str> {
        self.current.as_ref().map(|(url, _)| url.as_str())
    }

    /// Whether a navigation the agent asks for may open this address: an address of the origin the
    /// session is bound to, of one it was bound to before, or (with `direct_navigation`) of its
    /// reach, with an admitted address class. A redirect of that navigation is judged on its own.
    pub fn admits_navigation(&self, url: &str) -> bool {
        match (&self.active, &self.origin) {
            (Some(active), _) => active.scope.route_navigation(url).is_ok(),
            (None, Some(origin)) => {
                http::Route::parse(url).is_ok_and(|route| origin.same_origin(&route))
            }
            (None, None) => false,
        }
    }

    /// Whether a navigation moved the session to another origin since this was last asked.
    pub fn take_origin_change(&mut self) -> bool {
        std::mem::take(&mut self.origin_changed)
    }

    /// Binds the legacy selector allowlist of the origin the session moved to; `None` lifts the
    /// restriction. Until this is called after a move, every element action is denied.
    pub fn rebind_selector_controls(&mut self, rules: Option<Vec<SelectorRule>>) -> Result<()> {
        if self.semantic_refs.is_published() {
            return Err(Error::InvalidInput);
        }
        self.selector_controls = None;
        let Some(rules) = rules else {
            return Ok(());
        };
        self.restrict_selector_controls(rules).inspect_err(|_| {
            self.selector_controls = Some(Vec::new());
        })
    }

    /// Completes a navigation that may have changed the origin. A document that was restored
    /// instead of served (back/forward cache) is bound here; the driver's own origin-bound state
    /// is dropped and the move is kept for `take_origin_change`.
    pub(crate) fn settle_origin(&mut self) -> Result<()> {
        let Some(active) = self.active.as_mut() else {
            return Ok(());
        };
        if let Some(url) = self.current.as_ref().and_then(|(url, _)| scope::parse(url).ok()) {
            let cdp = self.cdp.as_mut().ok_or(Error::Browser)?;
            let target = scoped::Target {
                session: &self.session,
                frame: &self.frame,
            };
            active.leave_origin(cdp, target, &url)?;
        }
        if std::mem::take(&mut active.origin_changed) {
            self.origin_changed = true;
            self.pending_form = None;
            self.semantic_refs.clear();
            self.gestures = Default::default();
            self.selector_controls = Some(Vec::new());
        }
        Ok(())
    }
}
