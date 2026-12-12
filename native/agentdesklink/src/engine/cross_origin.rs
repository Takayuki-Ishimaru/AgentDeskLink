//! A browser session that a navigation takes to another origin.
//!
//! A session is opened on one origin and everything it may do is decided for that origin: the
//! policy target (`Session::target`: selector controls, visual masks, gesture surfaces), the
//! origin a write may go to, and what the agent is told. The settings may let a top-level
//! navigation move the session, the way the previous server did:
//!
//! * `allowAllBrowserOrigins` (or every operation without `restrictTargets`): `navigate`,
//!   `follow_link`, `back` and the redirects of a navigation may reach any HTTP(S) origin whose
//!   address class the settings admit (loopback only with `allowLoopback` and as a literal,
//!   private ranges only with `allowPrivateNetwork`).
//! * Listed `browserOrigins` without that grant: a server redirect may take the session to another
//!   listed origin (a sign-in that passes through an identity provider) and the session may return
//!   to an origin it has been on; `navigate` and `follow_link` cannot open a new origin by
//!   themselves and fail with `origin_not_allowed`. With every operation allowed they can.
//! * A legacy policy file may list an origin in `allowedOrigins` without giving it a browser
//!   target (`Config::transit_origins`). Such an origin is never opened, listed or captured; a
//!   redirect may pass a session through it, like through any other listed origin.
//! * Anything else is refused as before: a redirect to a destination that is not admitted fails
//!   the navigation with the reason `redirect_origin_not_allowed` and the `origin` of the refused
//!   destination (scheme, host and port only), and a failed navigation closes the session. A
//!   `navigate` that is refused before anything was sent (`origin_not_allowed`) leaves the
//!   session as it was.
//!
//! The driver moves its network binding in its mediator before the new document exists (see the
//! driver's `cross_origin` module). When the navigation returns, still under the session lock,
//! `settle_origin` moves the rest, or closes the session when it cannot:
//!
//! * **Policy.** The session takes the policy target that `adl_open` of the new address would get:
//!   a target registered for the origin, the unlisted policy of `allowAllBrowserOrigins`, or, for
//!   a listed origin of a legacy configuration that has no target of its own, a transit policy
//!   without any grant of a target: no capture, no gesture and no selector rule ("the grants of a
//!   target do not follow the session"); the operation tier still applies there.
//!   The driver denies every element action from the move until that policy's selector rules are
//!   bound, so the old origin's rules are never applied to the new document.
//! * **Privileges that cannot move.** Trusted pointer input, HTML5 drag, compatibility hover/press
//!   and a manual handoff are set up when Chromium is launched, for one origin. A session that has
//!   one never leaves its origin (the driver gives it no reach), and a session without them that
//!   lands on an origin that would have one is closed rather than used with the wrong profile.
//! * **Writes.** The pending approval of the session, a held page write included, is withdrawn
//!   (the driver has already given the paused request up): a write is only ever the one
//!   same-origin write of an action on the document it was observed on. The answer to a held or
//!   approved POST is still never followed, to any origin. A human's denial is kept: its tombstone
//!   is the digest of the denied request, so it can only ever match that same request again.
//! * **What the agent held.** The revision advances; element ids, the paging cursor, the
//!   observation history (so `since_revision` cannot compare two origins), the remembered
//!   expected-target facts, the document anchor and stored captures of the session are dropped.
//! * **Cookies.** A normal session keeps none and none are carried: the driver sends none of the
//!   browser's cookies and empties the browser's jar at the move.
//! * **Reporting.** The result of the action (or of `adl_open`, when the first navigation was
//!   redirected) names the new origin (`origin`: scheme, host and port only); intermediate hops
//!   are not reported. Warnings keep naming origins only. The audit log records `origin_changed`
//!   for the session, like every other record without any address.
//! * **What stays as it was.** New subresource reads stay closed for the rest of a session after
//!   its first element interaction, also on the origin it moves to; a clicked link (as opposed to
//!   `follow_link`), a key press and a page's own navigation never leave the origin; an
//!   observation that finds the document on an origin the session is not bound to closes the
//!   session.

use std::collections::{BTreeMap, BTreeSet};

use adl_chromium_driver::SelectorAction;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    AuditEvent, Backend, BrowserTarget, Engine, Failure, ObservationHistory, STALE, Session,
    failure_detail::ORIGIN_NOT_ALLOWED,
};
use crate::config::Config;

/// Registers the transit policy of every listed origin that has no target of its own (a legacy
/// configuration lists origins and targets separately). A transit policy is never listed and never
/// opened; it only receives a session that a redirect took there. It carries no grant of any
/// target: no capture, no gesture surface and, where element actions are granted per selector
/// (the legacy selector mode), no selector. Where the operation tier decides element actions, it
/// decides them there too.
pub(super) fn transit_targets(
    config: &Config,
    targets: &mut BTreeMap<String, BrowserTarget>,
) -> BTreeSet<String> {
    let per_selector =
        targets.is_empty() || targets.values().any(|target| target.selector_controls.is_some());
    let mut transit = BTreeSet::new();
    for origin in &config.transit_origins {
        if targets.values().any(|target| target.origin == *origin) {
            continue;
        }
        let id = format!("t_{}", Uuid::new_v4());
        targets.insert(
            id.clone(),
            BrowserTarget {
                origin: origin.clone(),
                url: origin.clone(),
                label: origin.clone(),
                alias: None,
                selector_controls: per_selector.then(Vec::new),
                visual_masks: None,
                gestures: None,
                priority: usize::MAX,
            },
        );
        transit.insert(id);
    }
    transit
}

impl Engine {
    /// The policy target `adl_open` gives a document address, if the origin has one.
    pub(super) fn open_policy(&self, origin: &str, url: &str) -> Option<String> {
        self.targets
            .iter()
            .filter(|(id, target)| target.origin == origin && !self.transit_targets.contains(*id))
            .min_by_key(|(_, target)| (target.url != url, target.priority))
            .map(|(id, _)| id.clone())
            .or_else(|| self.any_origin_target.clone())
    }

    /// The policy target a session takes when a navigation lands it on `origin`, unless that
    /// origin needs privileges that only a launch can set up.
    fn landing_policy(&self, origin: &str, url: &str) -> Option<String> {
        if self.trusted_browser_input(origin) || self.html5_drag_origin(origin) {
            return None;
        }
        let id = self.open_policy(origin, url).or_else(|| {
            self.transit_targets
                .iter()
                .find(|id| self.targets.get(*id).is_some_and(|target| target.origin == origin))
                .cloned()
        })?;
        let policy = self.targets.get(&id)?;
        (!policy.compatibility_input(SelectorAction::Hover)
            && !policy.compatibility_input(SelectorAction::Press))
        .then_some(id)
    }

    /// The navigation reach a new session is launched with: the origins a redirect may take it
    /// to, whether that is every origin, and whether `navigate` and `follow_link` may go there
    /// themselves.
    pub(super) fn navigation_reach(&self, origin: &str) -> (Vec<String>, bool, bool) {
        let listed = self
            .config
            .origins
            .iter()
            .chain(&self.config.transit_origins)
            .filter(|listed| listed.as_str() != origin && self.landing_policy(listed, listed).is_some())
            .take(64)
            .cloned()
            .collect();
        (
            listed,
            self.config.all_browser_origins,
            self.config.all_browser_origins || self.config.all_operations,
        )
    }

    /// Whether `navigate` may take this session to `raw`, an address the settings admit: its own
    /// origin, or another one the session may open and that has a policy to land on.
    pub(super) fn admits_navigation(&self, session: &Session, raw: &str) -> bool {
        let Backend::Browser { driver, origin } = &session.backend else {
            return false;
        };
        let Some(url) = self.config.navigable_url(raw) else {
            return false;
        };
        let destination = url.origin().ascii_serialization();
        destination == *origin
            || (driver.admits_navigation(url.as_str())
                && self.landing_policy(&destination, url.as_str()).is_some())
    }

    /// After the first navigation of a session that is being opened: the origin and policy target
    /// it landed on, if a redirect took it away from the address that was asked for. The policy's
    /// selector rules are bound here; an origin without a policy to land on fails the open.
    pub(super) fn settle_opened(
        &self,
        driver: &mut adl_chromium_driver::Chromium,
    ) -> Result<Option<(String, String)>, Failure> {
        if !driver.take_origin_change() {
            return Ok(None);
        }
        let current = driver.document_origin().ok_or(ORIGIN_NOT_ALLOWED)?;
        let url = driver.document_url().unwrap_or(&current).to_owned();
        let target = self.landing_policy(&current, &url).ok_or(ORIGIN_NOT_ALLOWED)?;
        let rules = self.targets.get(&target).ok_or(ORIGIN_NOT_ALLOWED)?.selector_controls.clone();
        driver.rebind_selector_controls(rules).map_err(|_| ORIGIN_NOT_ALLOWED)?;
        Ok(Some((current, target)))
    }

    /// After a navigation of the session succeeded: if it moved the session to another origin,
    /// binds the session to that origin's policy and drops everything that belonged to the old
    /// one. Returns the new origin. A session that cannot be bound is closed.
    pub(super) fn settle_origin(&self, id: &str, session: &mut Session) -> Result<Option<String>, Failure> {
        let Backend::Browser { driver, origin } = &mut session.backend else {
            return Ok(None);
        };
        let moved = driver.take_origin_change();
        let Some(current) = driver.document_origin() else {
            return Ok(None);
        };
        if !moved && current == *origin {
            return Ok(None);
        }
        let url = driver.document_url().unwrap_or(&current).to_owned();
        let bound = self.landing_policy(&current, &url).filter(|target| {
            self.targets.get(target).is_some_and(|policy| {
                driver.rebind_selector_controls(policy.selector_controls.clone()).is_ok()
            })
        });
        let Some(target) = bound else {
            self.drop_browser_session(id, session);
            return Err(ORIGIN_NOT_ALLOWED);
        };
        *origin = current.clone();
        session.target = target;
        self.invalidate_pending(session, STALE);
        session.held_action = None;
        session.semantic_ids.clear();
        session.observation_cursor = None;
        session.observation_history = ObservationHistory::default();
        session.act.forget_document();
        self.visuals.drop_session(id);
        if let Err(error) = self.audit_event(AuditEvent::OriginChanged { session_id: id }) {
            self.drop_browser_session(id, session);
            return Err(error);
        }
        Ok(Some(current))
    }

    /// Closes a browser session that must not be used any further.
    fn drop_browser_session(&self, id: &str, session: &mut Session) {
        if let Backend::Browser { driver, .. } = &mut session.backend {
            driver.close();
        }
        session.lease.revoke();
        self.revoke_handoff(id);
        self.invalidate_pending(session, STALE);
        self.visuals.drop_session(id);
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(id);
        }
    }
}

/// The result of a navigation, naming the origin the session moved to (origin only).
pub(super) fn reply(id: &str, revision: u64, moved: Option<String>) -> Value {
    let mut reply = json!({"ok":true,"session_id":id,"revision":revision});
    if let Some(origin) = moved {
        reply["origin"] = json!(origin);
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn engine(settings: Value) -> Engine {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), settings.to_string()).unwrap();
        let args = ["--compat-config".into(), file.path().as_os_str().to_owned()];
        Engine::new(Config::load(&args).unwrap())
    }

    fn listed_targets(engine: &Engine) -> Vec<Value> {
        let reply = engine.dispatch("adl_targets", json!({}), &AtomicBool::new(false)).unwrap();
        reply["targets"].as_array().unwrap().clone()
    }

    // browser-cross-origin-redirect.test.ts: the provider is granted but has no target; "the grants
    // of a target do not follow the session to the provider".
    #[test]
    fn a_listed_origin_without_a_target_gets_a_transit_policy_without_grants() {
        let (site, idp) = ("https://site.example", "https://idp.example");
        let engine = engine(json!({
            "allowedOrigins":[site, idp],
            "browserTargets":[{"id":"p","label":"Site","classification":"PUBLIC","url":format!("{site}/start"),
                "controls":[{"selector":"#only","actions":["click"]}]}]
        }));
        // A redirect may lead to the provider; navigate and links may not open it themselves.
        assert_eq!(engine.navigation_reach(site), (vec![idp.to_owned()], false, false));
        assert_eq!(engine.navigation_reach(idp), (vec![site.to_owned()], false, false));
        // The transit policy is neither listed nor opened, and grants no element action or capture.
        let listed = listed_targets(&engine);
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0]["origin"], site);
        assert!(engine.open_policy(idp, idp).is_none());
        let transit = engine.landing_policy(idp, &format!("{idp}/authorize")).unwrap();
        let policy = &engine.targets[&transit];
        assert!(!policy.has_element_mutations() && policy.visual_masks.is_none() && policy.gestures.is_none());
        assert!(!policy.allows(SelectorAction::Click));
        // Returning lands on the site's own target, with its own rules.
        let home = engine.landing_policy(site, &format!("{site}/home")).unwrap();
        assert!(engine.targets[&home].allows(SelectorAction::Click));
        assert_ne!(home, transit);
        // An origin nobody granted has no policy to land on.
        assert!(engine.landing_policy("https://other.example", "https://other.example/").is_none());

        // Where the tier decides element actions, it decides them on the provider too; the
        // capture of the site's target still does not follow.
        let tiered = super::tests::engine(json!({
            "allowedOrigins":[site, idp], "operationMode":"standard",
            "browserTargets":[{"id":"p","label":"Site","classification":"PUBLIC","url":site,
                "visual":{"enabled":true}}]
        }));
        let transit = tiered.landing_policy(idp, idp).unwrap();
        let policy = &tiered.targets[&transit];
        assert!(policy.selector_controls.is_none() && policy.allows(SelectorAction::Click));
        assert!(policy.visual_masks.is_none() && policy.gestures.is_none());
        assert!(tiered.targets[&tiered.landing_policy(site, site).unwrap()].visual_masks.is_some());
    }

    #[test]
    fn the_broad_grants_decide_what_a_navigation_may_open_by_itself() {
        let origins = json!(["https://site.example", "https://idp.example"]);
        let targets = json!([{"id":"p","label":"Site","classification":"PUBLIC","url":"https://site.example"}]);
        let all = engine(json!({"allowAllBrowserOrigins":true,"allowedOrigins":origins,"browserTargets":targets}));
        let (_, any, direct) = all.navigation_reach("https://site.example");
        assert!(any && direct);
        // An unlisted origin lands on the unlisted policy of the grant, like adl_open of it.
        assert_eq!(
            all.landing_policy("https://other.example", "https://other.example/"),
            all.any_origin_target
        );
        assert!(all.any_origin_target.is_some());
        // Every operation, bound to the listed origins: they are opened directly, nothing else is.
        let routed = engine(json!({"allowAllOperations":true,"restrictTargets":true,"allowedOrigins":origins,
            "browserTargets":targets}));
        assert_eq!(
            routed.navigation_reach("https://site.example"),
            (vec!["https://idp.example".to_owned()], false, true)
        );
        assert!(routed.landing_policy("https://other.example", "https://other.example/").is_none());
        // Listed for transit is not granted: such an origin is reached, never opened.
        assert!(routed.config.allowed_url("https://idp.example/").is_none());
        assert!(routed.config.navigable_url("https://idp.example/").is_some());
        assert!(routed.config.navigable_url("https://other.example/").is_none());
        // One listed origin and no broad grant: nowhere to go.
        let single = engine(json!({"allowedOrigins":["https://site.example"],"browserTargets":targets}));
        assert_eq!(single.navigation_reach("https://site.example"), (Vec::new(), false, false));
    }
}
