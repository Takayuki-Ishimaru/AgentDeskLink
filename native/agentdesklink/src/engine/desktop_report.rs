//! What the native desktop path reports about itself: the adapter, its tier, what this platform
//! cannot offer and why a backend is missing (`adl_capabilities`), and the reasons of the desktop
//! failures (`reason`, `reason_message`, `workspace_setting`).
//!
//! Reasons name a setting or an installation step, never a path, a value or a secret. A failure is
//! matched to its reason by its (code, safe message) pair, as in `failure_detail`.

use std::sync::Mutex;

use serde_json::{Value, json};

use super::{DENIED, Engine, Failure};
use crate::{application, desktop::DesktopMode};

/// The Linux accessibility stack is missing. The text is the installation guidance and is also the
/// failure's safe message, as the original server reported it.
const ATSPI_GUIDANCE: &str = "The Linux accessibility stack is unavailable. Install python3-gi, gir1.2-atspi-2.0 and at-spi2-core, enable toolkit accessibility (gsettings set org.gnome.desktop.interface toolkit-accessibility true), then restart the MCP server.";
const AX_GUIDANCE: &str = "The macOS accessibility service is unavailable to the helper. Grant Accessibility permission to the AgentDeskLink native helper in System Settings > Privacy & Security > Accessibility, then restart the MCP server.";

pub(super) const ATSPI_UNAVAILABLE: Failure = Failure("E_BACKEND_UNAVAILABLE", ATSPI_GUIDANCE);
pub(super) const AX_UNAVAILABLE: Failure = Failure("E_BACKEND_UNAVAILABLE", AX_GUIDANCE);
/// The helper reports a consequential control (delete, confirm, send...) and no approval was given.
pub(super) const CONSEQUENTIAL: Failure = Failure(
    "E_APPROVAL_REQUIRED",
    "This native control is consequential and was not run.",
);
/// A control that reads as a credential or secret, found by the helper.
pub(super) const SENSITIVE_HELPER: Failure = Failure(
    "E_PRIVACY_BLOCKED",
    "The native control is labelled as a credential or secret and is never read or changed.",
);
/// A control that reads as a credential or secret, found from the observed element.
pub(super) const SENSITIVE: Failure = Failure(
    "E_POLICY_DENIED",
    "The native control is labelled as a credential or secret and is never read or changed.",
);
pub(super) const DISABLED: Failure = Failure(
    "E_POLICY_DENIED",
    "The native control is disabled in the application.",
);
/// `read_only`: no native mutation is granted at all.
pub(super) const NOT_GRANTED: Failure = Failure(
    "E_POLICY_DENIED",
    "Native desktop operations are not granted for this application.",
);
/// The helper did not confirm that it keeps the application's focus untouched, so the target is
/// observe-only even though the tier would permit actions.
pub(super) const MUTATIONS_UNAVAILABLE: Failure = Failure(
    "E_POLICY_DENIED",
    "This native target is observe-only: its helper did not confirm that actions leave focus untouched.",
);
pub(super) const FOCUS_CHANGED: Failure = Failure(
    "E_FOCUS_CHANGED",
    "The native target lost focus or its window may have closed.",
);
pub(super) const PLATFORM_UNSUPPORTED: Failure = Failure(
    "E_UNSUPPORTED_ACTION",
    "This feature is not supported on this platform.",
);

/// The reason and its text for a desktop failure.
pub(super) fn reason_of(failure: &Failure) -> Option<(&'static str, &'static str)> {
    let known: [(&Failure, &str, &str); 10] = [
        (&ATSPI_UNAVAILABLE, "linux_accessibility_unavailable", ATSPI_GUIDANCE),
        (&AX_UNAVAILABLE, "macos_accessibility_unavailable", AX_GUIDANCE),
        (
            &CONSEQUENTIAL,
            "consequential_operation",
            "This consequential operation requires an explicit operation grant. With agentdesklink.operationMode = ask a human can approve this one control through adl_prepare_desktop.",
        ),
        (
            &SENSITIVE_HELPER,
            "sensitive_control",
            "The control reads as a credential or secret. It is refused in every tier and is never read, filled or approved.",
        ),
        (
            &SENSITIVE,
            "sensitive_control",
            "The control reads as a credential or secret. It is refused in every tier and is never read, filled or approved.",
        ),
        (
            &DISABLED,
            "control_disabled",
            "The control is disabled in the application. Observe the session again and act on an enabled control.",
        ),
        (
            &NOT_GRANTED,
            "desktop_operation_not_granted",
            "Native desktop mutations are not granted for this application. Select agentdesklink.operationMode = standard for ordinary controls, grant allowAllOperations, or configure a trusted control allowlist (controlsPath) in the policy.",
        ),
        (
            &MUTATIONS_UNAVAILABLE,
            "desktop_mutations_unavailable",
            "The helper did not confirm that native actions leave the application's focus untouched, so this target is observe-only. Check adl_capabilities and the helper's platform requirements.",
        ),
        (
            &FOCUS_CHANGED,
            "desktop_focus_changed",
            "The desktop target lost focus or its window may have closed, so the session was closed. Check the screen, rediscover the target with adl_targets, then open a new session with adl_open and observe.",
        ),
        (
            &PLATFORM_UNSUPPORTED,
            "platform_unsupported",
            "This feature is not supported on this platform. Check adl_capabilities.platform_unsupported for the unavailable features.",
        ),
    ];
    known
        .iter()
        .find(|(known, ..)| known.0 == failure.0 && known.1 == failure.1)
        .map(|(_, reason, text)| (*reason, *text))
}

/// The setting that grants what a desktop reason says was missing.
pub(super) fn setting_of(reason: &str) -> Option<&'static str> {
    matches!(reason, "desktop_operation_not_granted" | "consequential_operation")
        .then_some("agentdesklink.operationMode")
}

/// The failure the helper's code stands for, when it has a specific one.
pub(super) fn from_helper(code: &str) -> Option<Failure> {
    Some(match code {
        crate::desktop::ATSPI_UNAVAILABLE => ATSPI_UNAVAILABLE,
        crate::desktop::AX_UNAVAILABLE => AX_UNAVAILABLE,
        "E_APPROVAL_REQUIRED" => CONSEQUENTIAL,
        "E_PRIVACY_BLOCKED" => SENSITIVE_HELPER,
        "E_FOCUS_CHANGED" => FOCUS_CHANGED,
        _ => return None,
    })
}

/// The failure of a mutation the engine refused before it reached the helper.
pub(super) fn refusal(writes: bool, mutations: bool, enabled: bool, sensitive: bool) -> Failure {
    if !writes {
        NOT_GRANTED
    } else if !mutations {
        MUTATIONS_UNAVAILABLE
    } else if sensitive {
        SENSITIVE
    } else if !enabled {
        DISABLED
    } else {
        DENIED
    }
}

/// The last reason a backend was found missing, and the session startup record.
#[derive(Default)]
pub(super) struct State {
    missing: Mutex<Option<(&'static str, &'static str)>>,
    pub(super) startup: super::startup_diagnostics::Startup,
}

impl State {
    /// Remembers why the backend is missing, or forgets it once the helper answered.
    pub(super) fn note(&self, failure: Option<&Failure>) {
        if let Ok(mut missing) = self.missing.lock() {
            *missing = failure
                .filter(|failure| {
                    failure.1 == ATSPI_UNAVAILABLE.1 || failure.1 == AX_UNAVAILABLE.1
                })
                .and_then(reason_of);
        }
    }

    fn missing(&self) -> Option<(&'static str, &'static str)> {
        self.missing.lock().ok().and_then(|missing| *missing)
    }
}

/// The adapter name, as the original server reported it before the helper's first probe.
fn adapter_name() -> &'static str {
    match std::env::consts::OS {
        "linux" => "linux_atspi_probe_required",
        "macos" => "macos_ax_probe_required",
        _ => "windows_uia_probe_required",
    }
}

/// What this platform's native path cannot offer; clients must not retry these on another target.
pub(super) fn platform_unsupported() -> Vec<&'static str> {
    if std::env::consts::OS == "linux" {
        vec!["physical_input", "interactive_desktop", "desktop_capture", "lifecycle"]
    } else {
        vec![]
    }
}

fn tier(mode: DesktopMode) -> &'static str {
    match mode {
        DesktopMode::ReadOnly => "read_only",
        DesktopMode::Standard => "standard",
        DesktopMode::Ask => "ask",
        DesktopMode::All => "all",
    }
}

impl Engine {
    /// The `desktop` entry of `adapters` in `adl_capabilities`.
    pub(super) fn desktop_capabilities(&self, writes: bool) -> Value {
        let mut entry = json!({"available":self.desktop.is_some(),"mutations":writes,
            "lifecycle":self.lifecycle_app_id().is_some(),"visual_capture":self.desktop_capture(),
            "interactive_input":self.desktop_interactive(),
            "actions":if writes {vec!["click","fill","check","select","scroll"]} else {vec![]},
            "adapter":if self.desktop.is_some() {adapter_name()} else {"unavailable"},
            "platform":std::env::consts::OS,
            "platform_unsupported":platform_unsupported(),
            "lifecycle_platform_supported":application::platform_supported()});
        let Some(config) = &self.config.desktop else {
            entry["tier"] = json!("none");
            entry["unavailable"] = json!({"reason":"desktop_not_configured",
                "reason_message":"No desktop application is granted to this server, so there is no native desktop adapter. Grant one application in the desktop configuration to enable it."});
            return entry;
        };
        entry["tier"] = json!(tier(config.operation_mode));
        entry["approval_available"] =
            json!(config.operation_mode == DesktopMode::Ask && self.config.broker.is_some());
        let mut limitations = vec![match (config.operation_mode, config.controls_path.is_some()) {
            (DesktopMode::All, _) => "The explicit native operation grant replaces the control allowlist; credentials stay refused.",
            (_, true) => "Native actions require a trusted control allowlist.",
            (DesktopMode::Standard | DesktopMode::Ask, false) => "operationMode standard/ask permits ordinary actions on non-sensitive, non-consequential controls; ask approves consequential controls one at a time; allowAllOperations or a trusted control allowlist widens this.",
            (DesktopMode::ReadOnly, false) => "The read_only tier observes only; no native action runs.",
        }];
        if std::env::consts::OS == "linux" {
            limitations.push("Linux desktop control uses AT-SPI2 semantic actions only. Physical input, window capture and lifecycle are platform_unsupported.");
        }
        entry["limitations"] = json!(limitations);
        if let Some((reason, text)) = self.desktop_state.missing() {
            entry["unavailable"] = json!({"reason":reason,"reason_message":text});
        }
        entry
    }

    /// Notes the outcome of a helper call for the next `adl_capabilities`.
    pub(super) fn note_desktop_outcome(&self, failure: Option<&Failure>) {
        self.desktop_state.note(failure);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_failure_has_its_own_reason_and_no_text_names_a_path() {
        let failures = [
            ATSPI_UNAVAILABLE,
            AX_UNAVAILABLE,
            CONSEQUENTIAL,
            SENSITIVE_HELPER,
            SENSITIVE,
            DISABLED,
            NOT_GRANTED,
            MUTATIONS_UNAVAILABLE,
            PLATFORM_UNSUPPORTED,
            FOCUS_CHANGED,
        ];
        let mut reasons = Vec::new();
        for failure in failures {
            let (reason, text) = reason_of(&failure).unwrap();
            for part in [failure.1, text] {
                assert!(!part.contains(":\\") && !part.contains("/home"), "{part}");
            }
            reasons.push(reason);
        }
        reasons.sort_unstable();
        reasons.dedup();
        // The two sensitive failures share a reason by design.
        assert_eq!(reasons.len(), failures.len() - 1);
    }

    #[test]
    fn the_old_installation_guidance_is_kept_word_for_word() {
        assert_eq!(
            ATSPI_UNAVAILABLE.1,
            "The Linux accessibility stack is unavailable. Install python3-gi, gir1.2-atspi-2.0 and at-spi2-core, enable toolkit accessibility (gsettings set org.gnome.desktop.interface toolkit-accessibility true), then restart the MCP server."
        );
    }

    #[test]
    fn refusals_are_told_apart_by_what_the_engine_knows() {
        assert_eq!(refusal(false, true, true, false).1, NOT_GRANTED.1);
        assert_eq!(refusal(true, false, true, false).1, MUTATIONS_UNAVAILABLE.1);
        assert_eq!(refusal(true, true, true, true).1, SENSITIVE.1);
        assert_eq!(refusal(true, true, false, false).1, DISABLED.1);
        assert_eq!(setting_of("desktop_operation_not_granted"), Some("agentdesklink.operationMode"));
        assert_eq!(setting_of("control_disabled"), None);
    }

    #[test]
    fn a_backend_reason_is_remembered_until_the_helper_answers() {
        let state = State::default();
        assert!(state.missing().is_none());
        state.note(Some(&ATSPI_UNAVAILABLE));
        assert_eq!(state.missing().unwrap().0, "linux_accessibility_unavailable");
        state.note(Some(&NOT_GRANTED));
        assert!(state.missing().is_none(), "only a missing backend is remembered");
        state.note(Some(&AX_UNAVAILABLE));
        assert_eq!(state.missing().unwrap().0, "macos_accessibility_unavailable");
        state.note(None);
        assert!(state.missing().is_none());
    }
}
