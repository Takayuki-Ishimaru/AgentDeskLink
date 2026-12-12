use crate::{Reply, approval::only_keys};
use serde_json::{Value, json};

const DESKTOP_UNAVAILABLE: &str = "このパッケージには Rust ランタイム用のデスクトップ操作ヘルパーがありません。 / This package has no desktop helper for the Rust runtime.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    All,
    Ask,
    Standard,
    ReadOnly,
}

impl Mode {
    fn parse(input: &Value) -> Option<Self> {
        match input.as_str()? {
            "all" => Some(Self::All),
            "ask" => Some(Self::Ask),
            "standard" => Some(Self::Standard),
            "read_only" => Some(Self::ReadOnly),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Ask => "ask",
            Self::Standard => "standard",
            Self::ReadOnly => "read_only",
        }
    }
}

fn tier_plan(mode: Mode) -> Value {
    let confirm_all = mode == Mode::All;
    let mut writes = vec![json!({"key": "allowAllOperations", "value": confirm_all})];
    if !confirm_all {
        writes.push(json!({"key": "allowPhysicalInput", "value": false}));
        if mode == Mode::Ask {
            writes.push(json!({"key": "allowAllApplications", "value": false}));
        }
        writes.push(json!({"key": "operationMode", "value": mode.name()}));
    }
    json!({"confirmAll": confirm_all, "writes": writes})
}

fn message(value: &Value) -> Option<Option<&str>> {
    match value {
        Value::Null => Some(None),
        Value::String(text) => Some(Some(text)),
        _ => None,
    }
}

pub(crate) fn supports_window_images(platform: &str) -> bool {
    matches!(platform, "win32" | "darwin")
}

struct Projection<'a> {
    helper_available: bool,
    approval_available: bool,
    desktop_path_absolute: bool,
    native_status: Option<&'a str>,
    permission_error: Option<&'a str>,
    host_conflict: Option<&'a str>,
}

impl<'a> Projection<'a> {
    fn parse(request: &'a Value) -> Option<Self> {
        Some(Self {
            helper_available: request["helperAvailable"].as_bool()?,
            approval_available: request["approvalAvailable"].as_bool()?,
            desktop_path_absolute: request["desktopPathAbsolute"].as_bool()?,
            native_status: message(&request["nativeStatus"])?,
            permission_error: message(&request["permissionError"])?.filter(|text| !text.is_empty()),
            host_conflict: message(&request["hostConflict"])?.filter(|text| !text.is_empty()),
        })
    }

    fn render(self, native: bool, request: &Value) -> Option<Value> {
        if !native {
            let reasons: Vec<_> = self.host_conflict.into_iter().collect();
            return Some(json!({"native": null, "reasons": reasons}));
        }
        let mut reasons = vec![self.native_status?];
        let mode = Mode::parse(&request["mode"]).filter(|mode| *mode != Mode::All)?;
        let selected_mode = if request["allOperations"].as_bool()? {
            Mode::All
        } else {
            mode
        };
        let workspace_ready = request["workspaceReady"].as_bool()?;
        let runtime_active = request["active"].as_bool()?;
        let active = workspace_ready && runtime_active;
        // The runtime's own rule: all operations need no approval host, ask
        // needs one, and without it nothing is confirmed, so nothing is done.
        let effective_mode = match (active, selected_mode, self.approval_available) {
            (true, Mode::All, _) => Mode::All,
            (true, Mode::Ask, true) => Mode::Ask,
            (true, Mode::Standard, _) => Mode::Standard,
            _ => Mode::ReadOnly,
        };
        let image_target_ready = request["imageTargetReady"].as_bool()?
            && self.helper_available
            && self.desktop_path_absolute;
        let image_granted = request["imageGranted"].as_bool()?;
        let image_eligible = active && image_target_ready;
        if !self.helper_available {
            reasons.push(DESKTOP_UNAVAILABLE);
        }
        reasons.extend(self.permission_error);
        reasons.extend(self.host_conflict);
        let images = image_eligible && image_granted;
        let mut overrides = json!({
            "operationMode": effective_mode.name(),
            "allowAllOperations": effective_mode == Mode::All,
            "allowUnredactedImages": images,
        });
        // The reach grants (all URLs, all applications, private network,
        // personal data) take effect as configured and are not overridden
        // while the runtime is active. Physical input also needs the window
        // image and a tier that mutates without a per-action approval.
        if !active {
            for key in [
                "allowAllBrowserOrigins",
                "allowAllApplications",
                "allowPrivateNetwork",
                "allowPersonalData",
            ] {
                overrides[key] = json!(false);
            }
        }
        if !images || !matches!(effective_mode, Mode::All | Mode::Standard) {
            overrides["allowPhysicalInput"] = json!(false);
        }
        Some(json!({
            "native": {
                "showDesktopApp": self.helper_available && self.desktop_path_absolute,
                "controls": {
                    "selectedMode": selected_mode.name(),
                    "windowImagesEditable": workspace_ready && (image_eligible || image_granted),
                },
                "overrides": overrides,
            },
            "reasons": reasons,
        }))
    }
}

pub fn run(request: &Value) -> Reply {
    let invalid = || "invalid panel permission input".to_owned();
    let native = request["native"].as_bool().ok_or_else(invalid)?;
    match request["kind"].as_str() {
        Some("tier") if only_keys(request, &["kind", "native", "mode"]) => {
            let mode = Mode::parse(&request["mode"]).ok_or_else(invalid)?;
            // Both runtimes honour every tier, so the plan is the same.
            let _ = native;
            Ok(tier_plan(mode))
        }
        Some("windowImages")
            if only_keys(
                request,
                &[
                    "kind",
                    "native",
                    "platform",
                    "workspaceReady",
                    "helperAvailable",
                    "explicitApp",
                ],
            ) =>
        {
            let platform = request["platform"].as_str().ok_or_else(invalid)?;
            let workspace = request["workspaceReady"].as_bool().ok_or_else(invalid)?;
            let helper = request["helperAvailable"].as_bool().ok_or_else(invalid)?;
            let app = request["explicitApp"].as_bool().ok_or_else(invalid)?;
            Ok(json!(
                native && supports_window_images(platform) && workspace && helper && app
            ))
        }
        Some("grant") if only_keys(request, &["kind", "native", "key", "verifiedImages"]) => {
            let key = request["key"].as_str().ok_or_else(invalid)?;
            let verified_images = request["verifiedImages"].as_bool().ok_or_else(invalid)?;
            // Every workspace grant is honoured by the runtime. Window
            // images still need a helper that can capture the granted target.
            Ok(json!(
                native
                    && match key {
                        "allowUnredactedImages" => verified_images,
                        "allowLoopback"
                        | "allowAllBrowserOrigins"
                        | "allowAllApplications"
                        | "allowPrivateNetwork"
                        | "allowPersonalData"
                        | "allowPhysicalInput" => true,
                        _ => false,
                    }
            ))
        }
        Some("projection")
            if only_keys(
                request,
                &[
                    "kind",
                    "native",
                    "helperAvailable",
                    "approvalAvailable",
                    "desktopPathAbsolute",
                    "nativeStatus",
                    "permissionError",
                    "hostConflict",
                    "mode",
                    "allOperations",
                    "active",
                    "workspaceReady",
                    "imageTargetReady",
                    "imageGranted",
                ],
            ) =>
        {
            Projection::parse(request)
                .and_then(|projection| projection.render(native, request))
                .ok_or_else(invalid)
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tier(native: bool, mode: &str) -> Value {
        run(&json!({"kind": "tier", "native": native, "mode": mode})).unwrap()
    }

    fn projection(native: bool, helper: bool, approval: bool, absolute: bool) -> Value {
        json!({
            "kind": "projection",
            "native": native,
            "helperAvailable": helper,
            "approvalAvailable": approval,
            "desktopPathAbsolute": absolute,
            "nativeStatus": "Native status",
            "mode": "ask",
            "allOperations": false,
            "active": true,
            "workspaceReady": true,
            "imageTargetReady": false,
            "imageGranted": false,
        })
    }

    #[test]
    fn every_tier_preserves_confirmation_and_write_order() {
        for native in [false, true] {
            assert_eq!(
                tier(native, "all"),
                json!({"confirmAll": true, "writes": [{"key": "allowAllOperations", "value": true}]}),
            );
        }
        for native in [false, true] {
            assert_eq!(
                tier(native, "ask"),
                json!({"confirmAll": false, "writes": [
                    {"key": "allowAllOperations", "value": false},
                    {"key": "allowPhysicalInput", "value": false},
                    {"key": "allowAllApplications", "value": false},
                    {"key": "operationMode", "value": "ask"},
                ]}),
            );
            for mode in ["read_only", "standard"] {
                assert_eq!(
                    tier(native, mode),
                    json!({"confirmAll": false, "writes": [
                        {"key": "allowAllOperations", "value": false},
                        {"key": "allowPhysicalInput", "value": false},
                        {"key": "operationMode", "value": mode},
                    ]}),
                );
            }
        }
    }

    #[test]
    fn native_overrides_depend_on_broker_helper_and_absolute_path() {
        for helper in [false, true] {
            for approval in [false, true] {
                for absolute in [false, true] {
                    let effective = run(&projection(true, helper, approval, absolute)).unwrap();
                    assert_eq!(
                        effective["native"],
                        json!({
                            "showDesktopApp": helper && absolute,
                            "controls": {"selectedMode": "ask", "windowImagesEditable": false},
                            "overrides": {
                                "operationMode": if approval { "ask" } else { "read_only" },
                                "allowAllOperations": false,
                                "allowPhysicalInput": false,
                                "allowUnredactedImages": false,
                            },
                        })
                    );
                    assert_eq!(
                        effective["reasons"],
                        if helper {
                            json!(["Native status"])
                        } else {
                            json!(["Native status", DESKTOP_UNAVAILABLE])
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn reasons_are_ordered_and_compatibility_only_appends_conflict() {
        let mut input = projection(true, false, false, true);
        input["permissionError"] = json!("Invalid permission");
        input["hostConflict"] = json!("Host conflict");
        assert_eq!(
            run(&input).unwrap()["reasons"],
            json!([
                "Native status",
                DESKTOP_UNAVAILABLE,
                "Invalid permission",
                "Host conflict"
            ]),
        );
        input["native"] = json!(false);
        assert_eq!(
            run(&input).unwrap(),
            json!({"native": null, "reasons": ["Host conflict"]}),
        );
        input["hostConflict"] = json!("");
        assert_eq!(run(&input).unwrap(), json!({"native": null, "reasons": []}));
        input["native"] = json!(true);
        input["permissionError"] = Value::Null;
        assert_eq!(
            run(&input).unwrap()["reasons"],
            json!(["Native status", DESKTOP_UNAVAILABLE]),
        );
    }

    #[test]
    fn selection_remains_visible_without_active_operations_or_a_broker() {
        for (mode, all, active, broker, selected, effective) in [
            ("read_only", false, true, true, "read_only", "read_only"),
            ("standard", false, true, false, "standard", "standard"),
            ("standard", false, false, false, "standard", "read_only"),
            ("standard", true, true, false, "all", "all"),
            ("standard", true, true, true, "all", "all"),
            ("read_only", true, true, false, "all", "all"),
            ("standard", true, false, true, "all", "read_only"),
            ("ask", false, true, false, "ask", "read_only"),
            ("ask", false, true, true, "ask", "ask"),
        ] {
            let mut input = projection(true, true, broker, true);
            input["mode"] = json!(mode);
            input["allOperations"] = json!(all);
            input["active"] = json!(active);
            let result = run(&input).unwrap();
            assert_eq!(result["native"]["controls"]["selectedMode"], selected);
            let overrides = &result["native"]["overrides"];
            assert_eq!(overrides["operationMode"], effective);
            assert_eq!(overrides["allowAllOperations"], effective == "all");
            // Reach grants are shown as configured while the runtime runs,
            // and as ineffective while it is stopped or untrusted.
            for key in [
                "allowAllBrowserOrigins",
                "allowAllApplications",
                "allowPrivateNetwork",
                "allowPersonalData",
            ] {
                assert_eq!(
                    overrides.get(key),
                    (!active).then_some(&json!(false)),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn physical_input_follows_the_window_image_and_an_unconfirmed_tier() {
        for (mode, all, images, overridden) in [
            ("standard", true, true, false),
            ("standard", false, true, false),
            ("ask", false, true, true),
            ("read_only", false, true, true),
            ("standard", true, false, true),
        ] {
            let mut input = projection(true, true, true, true);
            input["mode"] = json!(mode);
            input["allOperations"] = json!(all);
            input["imageTargetReady"] = json!(images);
            input["imageGranted"] = json!(images);
            let result = run(&input).unwrap();
            assert_eq!(
                result["native"]["overrides"].get("allowPhysicalInput"),
                overridden.then_some(&json!(false)),
                "{mode} {all} {images}"
            );
        }
    }

    #[test]
    fn image_grant_requires_a_valid_native_target_and_suitable_platform() {
        for platform in ["win32", "darwin", "linux", "freebsd"] {
            for (workspace, helper, target) in [
                (true, true, true),
                (false, true, true),
                (true, false, true),
                (true, true, false),
            ] {
                assert_eq!(
                    run(&json!({
                        "kind": "windowImages", "native": true, "platform": platform,
                        "workspaceReady": workspace, "helperAvailable": helper, "explicitApp": target,
                    })).unwrap(),
                    matches!(platform, "win32" | "darwin") && workspace && helper && target,
                );
            }
        }
        for (key, verified, permitted) in [
            ("allowUnredactedImages", true, true),
            ("allowUnredactedImages", false, false),
            ("allowLoopback", false, true),
            ("allowAllApplications", false, true),
            ("allowAllBrowserOrigins", false, true),
            ("allowPrivateNetwork", false, true),
            ("allowPersonalData", false, true),
            ("allowPhysicalInput", false, true),
            ("allowAllOperations", true, false),
            ("unknownGrant", true, false),
        ] {
            assert_eq!(
                run(&json!({
                    "kind": "grant", "native": true, "key": key, "verifiedImages": verified,
                }))
                .unwrap(),
                permitted,
            );
        }
    }

    #[test]
    fn only_eligible_active_image_grants_are_effective_and_stale_grants_can_be_cleared() {
        for (workspace, active, target, granted, editable, effective) in [
            (true, true, true, true, true, true),
            (true, true, true, false, true, false),
            (true, true, false, false, false, false),
            (true, true, false, true, true, false),
            (true, false, true, true, true, false),
            (true, false, true, false, false, false),
            (false, true, true, true, false, false),
        ] {
            let mut input = projection(true, true, false, true);
            input["workspaceReady"] = json!(workspace);
            input["active"] = json!(active);
            input["imageTargetReady"] = json!(target);
            input["imageGranted"] = json!(granted);
            let result = run(&input).unwrap();
            assert_eq!(
                result["native"]["controls"]["windowImagesEditable"],
                editable
            );
            assert_eq!(
                result["native"]["overrides"]["allowUnredactedImages"],
                effective
            );
            assert_eq!(result["native"]["overrides"]["allowPhysicalInput"], false);
        }
    }

    #[test]
    fn malformed_facts_do_not_produce_writes_or_overrides() {
        for input in [
            json!({"native": true}),
            json!({"kind": "unknown", "native": true}),
            json!({"kind": "tier", "native": "yes", "mode": "ask"}),
            json!({"kind": "tier", "native": true}),
            json!({"kind": "tier", "native": true, "mode": "write"}),
            json!({"kind": "tier", "native": true, "mode": "ask", "target": 1}),
            json!({"kind": "projection", "native": false}),
        ] {
            assert!(run(&input).is_err(), "{input}");
        }
        for (key, value) in [
            ("helperAvailable", json!(1)),
            ("approvalAvailable", json!("true")),
            ("desktopPathAbsolute", Value::Null),
            ("nativeStatus", Value::Null),
            ("permissionError", json!(false)),
            ("hostConflict", json!([])),
            ("other", json!("extra")),
        ] {
            let mut input = projection(true, true, true, true);
            input[key] = value;
            assert!(run(&input).is_err(), "{input}");
        }
    }
}
