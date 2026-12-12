//! Tells the agent why something was refused: the `warnings` array of observations and action
//! results, and the `reason` of a failure.
//!
//! The driver keeps a bounded, origin-only record of what its request mediator refused. An action
//! result carries exactly what was refused during the action's own window (plus the flags
//! `network_blocked`, `subresources_blocked` and `write_blocked` derived from it); the first page of
//! an observation carries what was refused between actions. Each entry is delivered once.

use adl_chromium_driver::{
    DriverError,
    warnings::{self as driver, Warning},
};
use serde_json::{Value, json};

use super::{
    Action, Backend, CONTROL_NOT_GRANTED, Engine, Failure, Observe, PAGE_WRITE_APPROVAL_UNAVAILABLE,
    PAGE_WRITE_UNAPPROVABLE, Reply, ScrollDirection,
};

/// Entries and bytes of the unreported refusals one observation carries; the rest waits.
const OBSERVATION_ENTRIES: usize = 8;
const OBSERVATION_BYTES: usize = 1536;

const SCROLL_AT_EDGE: &str = "scroll_at_edge";
const CONTAINED_ACTION: &str = "contained_action";

pub(super) const PENDING_OTHER: Failure = Failure(
    "E_APPROVAL_REQUIRED",
    "This session already has a pending confirmation. Check its status before preparing another write.",
);
const TLS_FAILED: Failure = Failure(
    "E_BACKEND_UNAVAILABLE",
    "The TLS handshake with the destination failed.",
);
const TRANSPORT_FAILED: Failure = Failure(
    "E_BACKEND_UNAVAILABLE",
    "The connection to the destination failed before a usable response was returned.",
);
const PROXY_UNREACHABLE: Failure = Failure(
    "E_BACKEND_UNAVAILABLE",
    "The configured proxy could not be reached.",
);
const PROXY_REFUSED: Failure = Failure(
    "E_POLICY_DENIED",
    "The configured proxy refused the tunnel to the destination.",
);
const NO_CONTENT: Failure = Failure(
    "E_UNSUPPORTED_ACTION",
    "The navigation was answered with no content (HTTP 204/205); nothing was loaded and the session was closed.",
);
const REDIRECT_REFUSED: Failure = Failure(
    "E_POLICY_DENIED",
    "The navigation was redirected to an origin this session may not open; nothing of it was loaded.",
);
const NOT_SCROLLABLE: Failure = Failure(
    "E_UNSUPPORTED_ACTION",
    "Nothing to scroll: the page fits in the viewport.",
);

/// The failure that says why, when the driver recorded a reason that fits the error; the failure's
/// code stays the one the error maps to.
pub(super) fn refine(error: DriverError, failure: Failure) -> Failure {
    let cause = driver::take_cause();
    let Some(reason) = driver::take_failure_reason().or_else(|| {
        // A request the mediator did not serve (a form submission) has only the network's cause.
        cause.filter(|_| error == DriverError::Transport)
    }) else {
        return failure;
    };
    match (error, reason) {
        (DriverError::Transport | DriverError::Browser, driver::TLS_HANDSHAKE_FAILED) => TLS_FAILED,
        (DriverError::Transport | DriverError::Browser, driver::TRANSPORT_FAILURE) => TRANSPORT_FAILED,
        (DriverError::Transport | DriverError::Browser, driver::PROXY_UNREACHABLE) => PROXY_UNREACHABLE,
        (DriverError::Denied | DriverError::Transport, driver::PROXY_CONNECT_REFUSED) => PROXY_REFUSED,
        (DriverError::Unsupported, driver::NO_CONTENT) => NO_CONTENT,
        (DriverError::Denied, driver::REDIRECT_ORIGIN_NOT_ALLOWED) => {
            // The origin the redirect pointed at, never more of the address.
            match adl_chromium_driver::take_refused_redirect_origin() {
                Some(origin) => super::failure_detail::with_origin(REDIRECT_REFUSED, &origin),
                None => REDIRECT_REFUSED,
            }
        }
        (DriverError::Unsupported, driver::NOT_SCROLLABLE) => NOT_SCROLLABLE,
        _ => failure,
    }
}

/// The reason code of a failure and what to do about it, for failures that have one.
pub(super) fn reason_of(failure: &Failure) -> Option<(&'static str, &'static str)> {
    let message = failure.1;
    let known: [(&Failure, &str, &str); 11] = [
        (
            &REDIRECT_REFUSED,
            driver::REDIRECT_ORIGIN_NOT_ALLOWED,
            "The server redirected the navigation to another origin that is not granted to this session, so the redirect was not followed. The error's origin names where it pointed. If that origin should be reachable, grant it; the native browser closes a session whose navigation fails, so open the page again with adl_open.",
        ),
        (
            &PENDING_OTHER,
            "approval_pending_other_action",
            "Another approval request for this session is still waiting for a human decision. Wait for it with adl_approvals, or let it expire, before acting again.",
        ),
        (
            &PAGE_WRITE_UNAPPROVABLE,
            "request_not_approvable",
            "The page sent a write that cannot be shown to a human for approval (a body that is not JSON, form or plain text, one that is too large, a destination on another origin, or more than one write from one action), so it was blocked before it left. What the screen shows was not saved.",
        ),
        (
            &PAGE_WRITE_APPROVAL_UNAVAILABLE,
            "approval_unavailable",
            "Individual approval is unavailable: the approval host did not register this request, so it was blocked before it left. Check that the AgentDeskLink host is running with operationMode = ask.",
        ),
        (
            &CONTROL_NOT_GRANTED,
            "operation_not_granted",
            "No trusted operation grant matches this control. Review the policy controls or workspace operation permissions.",
        ),
        (
            &TLS_FAILED,
            driver::TLS_HANDSHAKE_FAILED,
            "The TLS handshake failed. Verify the destination certificate (a private or self-signed certificate authority is not trusted) and the proxy configuration.",
        ),
        (
            &TRANSPORT_FAILED,
            driver::TRANSPORT_FAILURE,
            "The connection to the destination failed at the transport level (refused, reset or interrupted) before a usable response was returned. Verify the destination is reachable, then retry.",
        ),
        (
            &PROXY_UNREACHABLE,
            driver::PROXY_UNREACHABLE,
            "The configured proxy could not be reached. Check agentdesklink.browserProxyServer and the network.",
        ),
        (
            &PROXY_REFUSED,
            driver::PROXY_CONNECT_REFUSED,
            "The configured proxy refused the tunnel. If it authorizes by hostname, enable agentdesklink.browserProxyConnectByHostname; otherwise check the proxy allow list.",
        ),
        (
            &NOT_SCROLLABLE,
            driver::NOT_SCROLLABLE,
            "Nothing to scroll: the page fits in the viewport and has no scrollable area, so everything is already in view. Use adl_observe to read it.",
        ),
        (
            &NO_CONTENT,
            driver::NO_CONTENT,
            "The navigation was answered with no content (HTTP 204/205), so there was nothing to load. The native browser closes a session whose navigation fails: open the page again with adl_open.",
        ),
    ];
    known
        .iter()
        .find(|(known, ..)| known.1 == message)
        .map(|(_, reason, text)| (*reason, *text))
}

/// A warning as the agent sees it.
pub(super) fn warning_value(warning: &Warning) -> Value {
    let mut value = json!({"code":warning.code,"count":warning.count});
    if let Some(origin) = &warning.origin {
        value["origin"] = json!(origin);
    }
    if let Some(kind) = warning.resource_type {
        value["resource_type"] = json!(kind);
    }
    if let Some(method) = warning.method {
        value["method"] = json!(method);
    }
    if let Some(message) = warning.message {
        value["message"] = json!(message);
    }
    value
}

/// Adds an action's window to its result: the notices and blocks as `warnings` and the flags a quick
/// reader needs. `network_blocked` marks requests the action itself set in motion (a navigation, a
/// fetch, a write), `subresources_blocked` counts the assets that were left out, and `write_blocked`
/// says a write was blocked, so the screen may show input that was not saved.
fn attach_action(reply: &mut Value, mut window: Vec<Warning>, scroll: Option<ScrollDirection>) {
    if let Some(direction) = scroll
        && reply["moved"] == false
    {
        window.insert(
            0,
            Warning {
                code: SCROLL_AT_EDGE,
                count: 1,
                origin: None,
                resource_type: None,
                method: None,
                message: Some(match direction {
                    ScrollDirection::Down => {
                        "Nothing scrolled: the page is already at the bottom. Scroll the other way or observe."
                    }
                    ScrollDirection::Up => {
                        "Nothing scrolled: the page is already at the top. Scroll the other way or observe."
                    }
                }),
            },
        );
    }
    if window
        .iter()
        .any(|warning| warning.code == driver::CONTAINED_REQUEST_BLOCKED)
    {
        let at = window.iter().take_while(|w| w.message.is_some()).count();
        window.insert(
            at,
            Warning {
                code: CONTAINED_ACTION,
                count: 1,
                origin: None,
                resource_type: None,
                method: None,
                message: Some(
                    "This control ran with the network closed to new requests: only requests the page was already making go on, and anything new is left out. A later attempt shows in the next observation.",
                ),
            },
        );
    }
    if window.is_empty() {
        return;
    }
    let blocks = || window.iter().filter(|warning| warning.message.is_none());
    let network_blocked = blocks().any(Warning::is_action_block);
    let write_blocked = blocks().any(Warning::is_write_block);
    let subresources: u64 = blocks()
        .filter(|warning| !warning.is_action_block())
        .map(|warning| warning.count)
        .sum();
    let Some(object) = reply.as_object_mut() else {
        return;
    };
    if network_blocked {
        object.insert("network_blocked".into(), json!(true));
    }
    if subresources > 0 {
        object.insert("subresources_blocked".into(), json!(subresources));
    }
    if write_blocked {
        object.insert("write_blocked".into(), json!(true));
    }
    object.insert(
        "warnings".into(),
        Value::Array(window.iter().map(warning_value).collect()),
    );
}

impl Engine {
    /// An observation: its first page also reports what the document had refused since the last report.
    pub(super) fn observe_delivering(&self, input: Observe, cancelled: &std::sync::atomic::AtomicBool) -> Reply {
        let id = input.session_id.clone();
        let first_page = input.cursor.is_none();
        let mut reply = self.observe(input, cancelled)?;
        if first_page && let Some(object) = reply.as_object_mut() {
            let warnings = self.take_document_warnings(&id);
            if !warnings.is_empty() {
                object.insert(
                    "warnings".into(),
                    Value::Array(warnings.iter().map(warning_value).collect()),
                );
            }
        }
        Ok(reply)
    }

    fn take_document_warnings(&self, id: &str) -> Vec<Warning> {
        let Ok(reference) = self.session(id) else {
            return Vec::new();
        };
        // A session that is busy elsewhere keeps its warnings for the next observation.
        let Ok(mut session) = reference.try_lock() else {
            return Vec::new();
        };
        match &mut session.backend {
            Backend::Browser { driver, .. } => driver.take_warnings(OBSERVATION_ENTRIES, OBSERVATION_BYTES),
            Backend::Desktop(_) => Vec::new(),
        }
    }

    /// An action: refusals during its window belong to its result. An action that failed reports
    /// nothing itself; what it caused shows in the next observation.
    pub(super) fn act_delivering(
        &self,
        input: Action,
        cancelled: &std::sync::atomic::AtomicBool,
        watch: Option<&mut Option<super::ConfirmationWatch>>,
    ) -> Reply {
        let id = input.session_id().to_owned();
        let direction = input.scroll_direction();
        let opened = self.with_browser(&id, |driver| driver.begin_warning_window());
        let result = self.act_audited(input, cancelled, watch);
        if opened.is_none() {
            return result;
        }
        let window = self
            .with_browser(&id, |driver| driver.end_warning_window(result.is_err()))
            .unwrap_or_default();
        let mut reply = result?;
        attach_action(&mut reply, window, direction);
        if driver::take_unrecorded_no_content() {
            // A session that records no refusals (a direct loopback one) kept its page on a 204/205.
            super::held_write::push_notice(&mut reply, driver::NO_CONTENT, driver::NO_CONTENT_NOTICE);
        }
        super::held_write::contained_notice(&mut reply);
        super::held_write::annotate(&mut reply, self.holds_page_writes());
        Ok(reply)
    }

    /// Runs `operation` on the session's browser driver when the session exists, is a browser one and
    /// is not busy elsewhere (an action holds the lock only while it runs; this runs around it).
    fn with_browser<T>(
        &self,
        id: &str,
        operation: impl FnOnce(&mut adl_chromium_driver::Chromium) -> T,
    ) -> Option<T> {
        let reference = self.session(id).ok()?;
        let start = std::time::Instant::now();
        let mut session = loop {
            match reference.try_lock() {
                Ok(session) => break session,
                Err(std::sync::TryLockError::WouldBlock) if start.elapsed() < std::time::Duration::from_millis(500) => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        };
        match &mut session.backend {
            Backend::Browser { driver, .. } => Some(operation(driver)),
            Backend::Desktop(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(code: &'static str, kind: &'static str, method: &'static str, count: u64) -> Warning {
        Warning {
            code,
            count,
            origin: Some("https://site.example".into()),
            resource_type: Some(kind),
            method: Some(method),
            message: None,
        }
    }

    #[test]
    fn action_flags_follow_what_the_action_set_in_motion() {
        let mut reply = json!({"ok":true,"revision":2});
        attach_action(
            &mut reply,
            vec![
                block(driver::METHOD_REQUIRES_APPROVAL, "fetch", "POST", 2),
                block(driver::ORIGIN_NOT_ALLOWED, "image", "GET", 3),
                block(driver::ORIGIN_NOT_ALLOWED, "script", "GET", 1),
            ],
            None,
        );
        assert_eq!(reply["network_blocked"], true);
        assert_eq!(reply["write_blocked"], true);
        assert_eq!(reply["subresources_blocked"], 4);
        let listed = reply["warnings"].as_array().unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0]["code"], "method_requires_approval");
        assert_eq!(listed[0]["count"], 2);
        assert_eq!(listed[0]["origin"], "https://site.example");
        assert_eq!(listed[0]["resource_type"], "fetch");
        assert_eq!(listed[0]["method"], "POST");
        assert!(listed[0].get("message").is_none());

        let mut only_assets = json!({"ok":true});
        attach_action(&mut only_assets, vec![block(driver::ORIGIN_NOT_ALLOWED, "image", "GET", 2)], None);
        assert!(only_assets.get("network_blocked").is_none());
        assert!(only_assets.get("write_blocked").is_none());
        assert_eq!(only_assets["subresources_blocked"], 2);

        let mut quiet = json!({"ok":true});
        attach_action(&mut quiet, Vec::new(), None);
        assert_eq!(quiet, json!({"ok":true}));
    }

    #[test]
    fn notices_carry_a_message_and_set_no_block_flags() {
        let mut reply = json!({"ok":true,"moved":false});
        attach_action(&mut reply, Vec::new(), Some(ScrollDirection::Down));
        assert_eq!(reply["warnings"][0]["code"], "scroll_at_edge");
        assert!(
            reply["warnings"][0]["message"]
                .as_str()
                .unwrap()
                .contains("bottom")
        );
        assert!(reply.get("network_blocked").is_none());
        let mut moved = json!({"ok":true,"moved":true});
        attach_action(&mut moved, Vec::new(), Some(ScrollDirection::Down));
        assert!(moved.get("warnings").is_none());
        let mut up = json!({"ok":true,"moved":false});
        attach_action(&mut up, Vec::new(), Some(ScrollDirection::Up));
        assert!(up["warnings"][0]["message"].as_str().unwrap().contains("top"));
    }

    #[test]
    fn containment_adds_a_notice_behind_the_notices_that_led() {
        let mut reply = json!({"ok":true});
        attach_action(
            &mut reply,
            vec![
                Warning {
                    code: driver::NO_CONTENT,
                    count: 1,
                    origin: None,
                    resource_type: None,
                    method: None,
                    message: Some("none"),
                },
                block(driver::CONTAINED_REQUEST_BLOCKED, "image", "GET", 1),
            ],
            None,
        );
        let codes: Vec<_> = reply["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| warning["code"].as_str().unwrap())
            .collect();
        assert_eq!(codes, ["no_content", "contained_action", "contained_request_blocked"]);
        assert_eq!(reply["subresources_blocked"], 1);
    }

    #[test]
    fn every_reasoned_failure_keeps_its_code_and_names_its_reason() {
        let cases = [
            (PENDING_OTHER, "E_APPROVAL_REQUIRED", "approval_pending_other_action"),
            (PAGE_WRITE_UNAPPROVABLE, "E_ACTION_UNCERTAIN", "request_not_approvable"),
            (PAGE_WRITE_APPROVAL_UNAVAILABLE, "E_ACTION_UNCERTAIN", "approval_unavailable"),
            (CONTROL_NOT_GRANTED, "E_APPROVAL_REQUIRED", "operation_not_granted"),
            (TLS_FAILED, "E_BACKEND_UNAVAILABLE", "tls_handshake_failed"),
            (TRANSPORT_FAILED, "E_BACKEND_UNAVAILABLE", "transport_failure"),
            (PROXY_UNREACHABLE, "E_BACKEND_UNAVAILABLE", "proxy_unreachable"),
            (PROXY_REFUSED, "E_POLICY_DENIED", "proxy_connect_refused"),
            (NO_CONTENT, "E_UNSUPPORTED_ACTION", "no_content"),
            (NOT_SCROLLABLE, "E_UNSUPPORTED_ACTION", "not_scrollable"),
        ];
        for (failure, code, reason) in cases {
            assert_eq!(failure.0, code, "{reason}");
            let (found, text) = reason_of(&failure).unwrap_or_else(|| panic!("{reason}"));
            assert_eq!(found, reason);
            assert!(!text.is_empty() && text.len() < 500, "{reason}");
            assert!(!text.contains("://") && !text.contains('\\'), "{reason}");
        }
        assert_eq!(reason_of(&super::super::TIMEOUT), None);
    }

    #[test]
    fn a_recorded_reason_refines_only_a_matching_error() {
        driver::clear_failure_reason();
        let plain = super::super::BROWSER;
        assert_eq!(refine(DriverError::Transport, plain).1, plain.1);
        for (error, reason, expected) in [
            (DriverError::Transport, driver::TLS_HANDSHAKE_FAILED, TLS_FAILED),
            (DriverError::Transport, driver::TRANSPORT_FAILURE, TRANSPORT_FAILED),
            (DriverError::Transport, driver::PROXY_UNREACHABLE, PROXY_UNREACHABLE),
            (DriverError::Denied, driver::PROXY_CONNECT_REFUSED, PROXY_REFUSED),
            (DriverError::Unsupported, driver::NO_CONTENT, NO_CONTENT),
            (DriverError::Unsupported, driver::NOT_SCROLLABLE, NOT_SCROLLABLE),
        ] {
            // The thread-local reason is set through a refused request in the driver; emulate it here.
            set_reason_for_test(reason);
            let base = super::super::BROWSER;
            assert_eq!(refine(error, base).1, expected.1, "{reason}");
            // A reason is taken once.
            assert_eq!(refine(error, base).1, base.1);
        }
        set_reason_for_test(driver::NO_CONTENT);
        assert_eq!(refine(DriverError::Transport, plain).1, plain.1);
    }

    fn set_reason_for_test(reason: &'static str) {
        driver::set_reason(reason);
    }
}
