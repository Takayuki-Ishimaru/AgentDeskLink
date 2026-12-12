//! The optional fields of a failure (`argument`, `limit`, `revision`, `request_id`,
//! `workspace_setting`, `policy_setting`), the `save` recovery state of save-like results, and the
//! reasons of the failures this layer adds.
//!
//! A failure is a `(code, message)` pair. The detail travels beside it in a thread-local that is
//! tied to the failure's code and message, so a detail left behind can never decorate another
//! failure. Details name arguments, limits and ids only: never a value, a path or a secret.

use std::cell::RefCell;

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Failure, STALE};

pub(super) const ORIGIN_NOT_ALLOWED: Failure = Failure(
    "E_POLICY_DENIED",
    "The address is on an origin this session may not open, or its origin is not granted.",
);
pub(super) const DOCUMENT_CHANGED: Failure = Failure(
    "E_STALE_STATE",
    "The page changed after it was observed. Observe it before continuing.",
);
pub(super) const TARGET_MISMATCH: Failure = Failure(
    "E_STALE_STATE",
    "The element is not the expected target. Observe it before continuing.",
);
pub(super) const APPROVAL_DENIED_AGAIN: Failure = Failure(
    "E_APPROVAL_DENIED",
    "This exact action was denied by a human; it is not asked again.",
);

#[derive(Clone, Default)]
struct Detail {
    code: &'static str,
    message: &'static str,
    argument: Option<String>,
    limit: Option<u64>,
    revision: Option<u64>,
    request_id: Option<Uuid>,
    origin: Option<String>,
}

thread_local! {
    static DETAIL: RefCell<Option<Detail>> = const { RefCell::new(None) };
}

pub(super) fn clear() {
    DETAIL.with(|slot| *slot.borrow_mut() = None);
}

fn update(failure: Failure, change: impl FnOnce(&mut Detail)) -> Failure {
    DETAIL.with(|slot| {
        let mut slot = slot.borrow_mut();
        let mut detail = match slot.take() {
            Some(detail) if detail.code == failure.0 && detail.message == failure.1 => detail,
            _ => Detail {
                code: failure.0,
                message: failure.1,
                ..Detail::default()
            },
        };
        change(&mut detail);
        *slot = Some(detail);
    });
    failure
}

/// The failure, naming the argument that was refused.
pub(super) fn with_argument(failure: Failure, name: &str) -> Failure {
    update(failure, |detail| detail.argument = valid_argument(name).then(|| name.to_owned()))
}

/// The failure, with the bound that was reached.
pub(super) fn with_limit(failure: Failure, limit: u64) -> Failure {
    update(failure, |detail| detail.limit = Some(limit))
}

/// The failure, with the request id a caller can look up with `adl_approvals`.
pub(super) fn with_request(failure: Failure, id: Uuid) -> Failure {
    update(failure, |detail| detail.request_id = Some(id))
}

/// The failure, with the origin (scheme, host and port, nothing else) it is about.
pub(super) fn with_origin(failure: Failure, origin: &str) -> Failure {
    let bare = origin.len() <= 256
        && (origin.starts_with("http://") || origin.starts_with("https://"))
        && origin.matches('/').count() == 2
        && !origin.contains(['?', '#', '@', ' ']);
    update(failure, |detail| detail.origin = bare.then(|| origin.to_owned()))
}

/// The session was at another revision than the caller expected: the revision to observe from.
pub(super) fn stale_at(revision: u64) -> Failure {
    update(STALE, |detail| detail.revision = Some(revision))
}

pub(super) fn changed_at(revision: u64) -> Failure {
    update(DOCUMENT_CHANGED, |detail| detail.revision = Some(revision))
}

fn valid_argument(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

/// The argument a deserialization error names, when it names one.
pub(super) fn argument_of(error: &serde_json::Error) -> Option<String> {
    let text = error.to_string();
    let quoted = |after: &str| {
        let rest = text.split_once(after)?.1;
        let name = rest.strip_prefix('`')?.split('`').next()?;
        valid_argument(name).then(|| name.to_owned())
    };
    if let Some(name) = quoted("missing field ").or_else(|| quoted("unknown field ")).or_else(|| quoted("duplicate field ")) {
        return Some(name);
    }
    if text.starts_with("unknown variant") {
        return Some(if text.contains("`navigate`") { "action" } else { "operation" }.to_owned());
    }
    None
}

/// The failure of an argument that did not decode.
pub(super) fn invalid(error: &serde_json::Error) -> Failure {
    match argument_of(error) {
        Some(name) => with_argument(super::INVALID, &name),
        None => super::INVALID,
    }
}

/// The reason and its text for the failures this layer adds.
fn reason_of(failure: &Failure) -> Option<(&'static str, &'static str)> {
    let known: [(&Failure, &str, &str); 4] = [
        (
            &ORIGIN_NOT_ALLOWED,
            "origin_not_allowed",
            "The URL's origin is not granted, or this session may not open it by itself: unless every origin is allowed, a session reaches another granted origin only through a server redirect and may return to origins it has been on. Open the page with adl_open to use another granted origin.",
        ),
        (
            &DOCUMENT_CHANGED,
            "document_changed",
            "The document was reloaded, redirected or changed its address after the revision you hold was observed. Observe the session again, then repeat the action at the new revision.",
        ),
        (
            &TARGET_MISMATCH,
            "expected_target_mismatch",
            "The element no longer has the role or name the action expected. Observe the session again and act on the element you meant.",
        ),
        (
            &APPROVAL_DENIED_AGAIN,
            "approval_denied",
            "A human denied this exact action. Repeating it does not ask again; a different action may.",
        ),
    ];
    known
        .iter()
        .find(|(known, ..)| known.1 == failure.1)
        .map(|(_, reason, text)| (*reason, *text))
}

/// The settings that grant what a reason says was missing.
fn settings_of(reason: &str) -> (Option<&'static str>, Option<&'static str>) {
    match reason {
        "operation_not_granted" => (Some("agentdesklink.operationMode"), Some("browserTargets[].controls")),
        "approval_unavailable" => (Some("agentdesklink.operationMode"), None),
        "origin_not_allowed" | "redirect_origin_not_allowed" => (
            Some("agentdesklink.browserOrigins"),
            Some("allowedOrigins (browserTargets alone does not grant)"),
        ),
        "proxy_connect_refused" | "proxy_unreachable" => (Some("agentdesklink.browserProxyServer"), None),
        "desktop_operation_not_granted" | "consequential_operation" => {
            (super::desktop_report::setting_of(reason), None)
        }
        _ => (None, None),
    }
}

/// Adds the detail of `failure` to the error object that is about to be returned, and takes it.
pub(super) fn decorate(failure: &Failure, error: &mut Value) {
    let detail = DETAIL
        .with(|slot| slot.borrow_mut().take())
        .filter(|detail| detail.code == failure.0 && detail.message == failure.1);
    if error.get("reason").is_none()
        && let Some((reason, text)) = reason_of(failure).or_else(|| super::desktop_report::reason_of(failure))
    {
        error["reason"] = json!(reason);
        error["reason_message"] = json!(text);
    }
    if let Some(detail) = detail {
        if let Some(argument) = detail.argument {
            error["argument"] = json!(argument);
        }
        if let Some(limit) = detail.limit {
            error["limit"] = json!(limit);
        }
        if let Some(revision) = detail.revision {
            error["revision"] = json!(revision);
        }
        if let Some(id) = detail.request_id {
            error["request_id"] = json!(id);
        }
        if let Some(origin) = detail.origin {
            error["origin"] = json!(origin);
        }
    }
    let reason = error.get("reason").and_then(Value::as_str).map(str::to_owned);
    if let Some(reason) = reason {
        let (workspace, policy) = settings_of(&reason);
        if let Some(setting) = workspace {
            error["workspace_setting"] = json!(setting);
        }
        if let Some(setting) = policy {
            error["policy_setting"] = json!(setting);
        }
        if let Some(save) = save_after_reason(&reason) {
            error["save"] = save;
        }
    }
}

fn save(state: &str, next_step: &str, retry_action: bool) -> Value {
    json!({"state":state,"next_step":next_step,"retry_action":retry_action})
}

/// What a caller should do about a write that a failure left unsaved.
pub(super) fn save_after_reason(reason: &str) -> Option<Value> {
    match reason {
        // A write the approval host could not be asked about never left the page.
        "request_not_approvable" | "approval_unavailable" => Some(save("draft_unsaved", "change_mode", false)),
        "background_write_blocked" => Some(save("draft_unsaved", "explicit_save", false)),
        "method_requires_approval" => Some(save("draft_unsaved", "change_mode", false)),
        "approval_denied" => Some(save("verification_required", "observe", false)),
        _ => None,
    }
}

/// The recovery state of an approval in `status`. A dispatched request is not proof that the
/// application persisted it: `submitted` says to observe.
pub(super) fn save_after_status(status: &str, sent: bool) -> Value {
    match status {
        "pending" => save("approval_pending", "wait_for_approval", false),
        _ if sent => save("submitted", "observe", false),
        // Nothing waits for a human: committing the same confirmation is the one step left.
        "approved" | "ready" => save("approval_pending", "retry_same_action", true),
        _ => save("verification_required", "observe", false),
    }
}

/// The recovery state of an input action: its write was blocked (the screen shows input that was
/// not saved) or it ran and its result is to be observed.
pub(super) fn save_after_action(write_blocked: bool) -> Value {
    if write_blocked {
        save("draft_unsaved", "change_mode", false)
    } else {
        save("verification_required", "observe", false)
    }
}

/// The recovery state of an input action whose write was refused because an earlier write of the
/// session still waits for its decision: settle that approval, then repeat the action.
pub(super) fn save_beside_pending() -> Value {
    save("draft_unsaved", "wait_for_approval", false)
}

/// The `save` of a row of `adl_approvals`.
pub(super) fn save_of_row(row: &Value) -> Value {
    save_after_status(
        row["status"].as_str().unwrap_or(""),
        row["sent"].as_bool().unwrap_or(false),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendered(failure: Failure) -> Value {
        let mut error = json!({"code":failure.0,"safe_message":failure.1});
        decorate(&failure, &mut error);
        error
    }

    #[test]
    fn save_states_ported_from_the_old_server() {
        // held fetch and blocked forms have distinct deterministic recovery
        assert_eq!(save_after_status("pending", false), save("approval_pending", "wait_for_approval", false));
        assert_eq!(save_after_status("approved", false)["next_step"], "retry_same_action");
        assert_eq!(save_after_status("approved", false)["retry_action"], true);
        // unsaved, sent and uncertain outcomes never invite replaying a dispatched action
        assert_eq!(save_after_action(true)["state"], "draft_unsaved");
        assert_eq!(save_after_action(false)["state"], "verification_required");
        assert_eq!(save_after_status("consumed", true)["state"], "submitted");
        for status in ["denied", "expired", "invalidated", "cancelled", "consumed"] {
            assert_eq!(save_after_status(status, false)["retry_action"], false, "{status}");
        }
        assert_eq!(save_after_status("ready", false)["retry_action"], true);
        // background writes direct the caller to an explicit Save action, not a mode change
        assert_eq!(save_after_reason("background_write_blocked").unwrap()["next_step"], "explicit_save");
        assert_eq!(save_after_reason("method_requires_approval").unwrap()["next_step"], "change_mode");
        assert_eq!(save_after_reason("operation_not_granted"), None);
        assert_eq!(
            save_of_row(&json!({"status":"consumed","sent":true,"request_id":"x"}))["state"],
            "submitted"
        );
    }

    #[test]
    fn an_origin_detail_is_an_origin_and_nothing_else() {
        clear();
        let named = rendered(with_origin(ORIGIN_NOT_ALLOWED, "https://www.example.com"));
        assert_eq!(named["origin"], "https://www.example.com");
        for leaky in [
            "https://www.example.com/path",
            "https://www.example.com?token=1",
            "https://user@www.example.com",
            "ftp://www.example.com",
            "www.example.com",
        ] {
            assert!(rendered(with_origin(ORIGIN_NOT_ALLOWED, leaky)).get("origin").is_none(), "{leaky}");
        }
        assert_eq!(settings_of("redirect_origin_not_allowed").0, Some("agentdesklink.browserOrigins"));
    }

    #[test]
    fn details_decorate_only_the_failure_they_were_set_for() {
        clear();
        let stale = rendered(stale_at(7));
        assert_eq!(stale["revision"], 7);
        assert!(stale.get("reason").is_none());
        // taken once
        assert!(rendered(STALE).get("revision").is_none());
        // a detail left behind never decorates another failure
        let _ = stale_at(9);
        let other = rendered(super::super::INVALID);
        assert!(other.get("revision").is_none());
        clear();
        let invalid = rendered(with_argument(super::super::INVALID, "expected_revision"));
        assert_eq!(invalid["argument"], "expected_revision");
        let limit = rendered(with_limit(super::super::LIMIT, 4));
        assert_eq!(limit["limit"], 4);
        let id = Uuid::new_v4();
        let denied = rendered(with_request(APPROVAL_DENIED_AGAIN, id));
        assert_eq!(denied["request_id"], json!(id));
        assert_eq!(denied["reason"], "approval_denied");
        assert_eq!(denied["save"]["retry_action"], false);
    }

    #[test]
    fn settings_hints_follow_the_reason_and_never_name_paths() {
        let origin = rendered(ORIGIN_NOT_ALLOWED);
        assert_eq!(origin["reason"], "origin_not_allowed");
        assert_eq!(origin["workspace_setting"], "agentdesklink.browserOrigins");
        assert!(origin["policy_setting"].as_str().unwrap().contains("allowedOrigins"));
        assert_eq!(settings_of("operation_not_granted").0, Some("agentdesklink.operationMode"));
        assert_eq!(settings_of("proxy_unreachable").0, Some("agentdesklink.browserProxyServer"));
        assert_eq!(settings_of("document_changed"), (None, None));
        for failure in [ORIGIN_NOT_ALLOWED, DOCUMENT_CHANGED, TARGET_MISMATCH, APPROVAL_DENIED_AGAIN] {
            let (_, text) = reason_of(&failure).unwrap();
            assert!(!text.contains("://") && !text.contains('\\') && text.len() < 400);
        }
    }

    #[test]
    fn arguments_come_from_the_decoder_and_are_names_only() {
        let missing = serde_json::from_value::<super::super::Close>(json!({})).err().unwrap();
        assert_eq!(argument_of(&missing).as_deref(), Some("session_id"));
        let unknown = serde_json::from_value::<super::super::Close>(json!({"session_id":"a","x_y":1})).err().unwrap();
        assert_eq!(argument_of(&unknown).as_deref(), Some("x_y"));
        let action = serde_json::from_value::<super::super::Action>(json!({"action":"fly"})).err().unwrap();
        assert_eq!(argument_of(&action).as_deref(), Some("action"));
        let bad = serde_json::from_value::<super::super::Close>(json!({"session_id":5})).err().unwrap();
        assert_eq!(argument_of(&bad), None);
        assert!(!valid_argument("a b"));
        assert!(!valid_argument(&"a".repeat(41)));
    }
}
