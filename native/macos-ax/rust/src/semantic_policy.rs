//! Decisions that gate one semantic `act`: revision, target, approval, the
//! policy tier or allowlist, and the per-action argument contract. Pure logic;
//! the Accessibility reads and writes stay in the macOS broker.
use crate::failure::{fail, Outcome};
use crate::labels::{consequential_label, role};
use crate::request::Request;
use crate::rules::Rule;
use crate::text_format::nfc;
use serde_json::Value;
use std::collections::HashMap;

pub struct ActPolicy<'a> {
    pub allow_all: bool,
    /// `--operation-mode` was given (standard or ask).
    pub tier: bool,
    pub ask: bool,
    pub rules: &'a HashMap<String, Rule>,
}

/// What the policy needs to know about the chosen element.
pub struct NodeFacts<'a> {
    pub identifier: &'a str,
    pub raw_role: &'a str,
    pub subrole: &'a str,
    pub name: &'a str,
    pub sensitive: bool,
    pub enabled: bool,
}

/// `expected_revision` must be a (non-boolean) number equal to the revision.
pub fn check_expected_revision(request: &Request, revision: i64) -> Outcome<()> {
    match request.get("expected_revision") {
        Some(Value::Number(number)) if number.as_f64() == Some(revision as f64) => Ok(()),
        _ => Err(fail("E_STALE_STATE")),
    }
}

/// The parent's one-shot host approval: accepted only by an ask-tier launch and
/// only as the literal `true`.
pub fn parse_approval(request: &Request, ask: bool) -> Outcome<bool> {
    match request.get("approved") {
        None => Ok(false),
        Some(Value::Bool(true)) if ask => Ok(true),
        Some(_) => Err(fail("E_INVALID_ARGUMENT")),
    }
}

/// Tier / allowlist decision. `same_identity` is the number of observed nodes
/// with the same identifier and raw role (the allowlist needs exactly one).
pub fn authorize(
    policy: &ActPolicy<'_>,
    node: &NodeFacts<'_>,
    action: &str,
    approved: bool,
    same_identity: usize,
) -> Outcome<()> {
    if !policy.allow_all && policy.tier {
        // Standard / ask tier: no allowlist, the shared vocabulary decides; scroll is exempt.
        if node.sensitive {
            return Err(fail("E_PRIVACY_BLOCKED"));
        }
        if action != "scroll"
            && !approved
            && (consequential_label(node.name) || consequential_label(node.identifier))
        {
            return Err(fail("E_APPROVAL_REQUIRED"));
        }
    } else if !policy.allow_all {
        let Some(rule) = policy.rules.get(&nfc(node.identifier)) else {
            return Err(fail("E_POLICY_DENIED"));
        };
        let role_matches = rule.role == node.raw_role || rule.role == role(node.raw_role);
        let subrole_matches = rule.subrole.as_deref().is_none_or(|sub| sub == node.subrole);
        if !rule.allowed.contains(action) || !role_matches || !subrole_matches {
            return Err(fail("E_POLICY_DENIED"));
        }
        if same_identity != 1 || node.sensitive {
            return Err(fail("E_POLICY_DENIED"));
        }
    }
    if !node.enabled {
        return Err(fail("E_POLICY_DENIED"));
    }
    Ok(())
}

/// The validated, action-specific arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    Fill(String),
    Click,
    Check(bool),
    Select,
    Scroll { up: bool },
}

/// Argument and role contract for each action. A control whose AX state still
/// has to be checked (settable, current checkbox value) is verified by the caller.
pub fn plan_action(action: &str, raw_role: &str, request: &Request) -> Outcome<Plan> {
    let unsupported = || fail("E_UNSUPPORTED_ACTION");
    let kind = role(raw_role);
    match action {
        "fill" => {
            let Some(value) = request.get("value").and_then(Value::as_str) else {
                return Err(unsupported());
            };
            if kind != "textbox" || value.len() > 4096 || value.contains('\0') {
                return Err(unsupported());
            }
            Ok(Plan::Fill(value.to_owned()))
        }
        "click" if kind == "button" => Ok(Plan::Click),
        "check" => match request.get("checked") {
            Some(Value::Bool(checked)) if kind == "checkbox" => Ok(Plan::Check(*checked)),
            _ => Err(unsupported()),
        },
        "select" if kind == "option" => Ok(Plan::Select),
        "scroll" => match request.get("direction").and_then(Value::as_str) {
            Some(direction @ ("up" | "down")) if kind == "scrollbar" => Ok(Plan::Scroll {
                up: direction == "up",
            }),
            _ => Err(unsupported()),
        },
        _ => Err(unsupported()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn request(value: Value) -> Request {
        match value {
            Value::Object(map) => map,
            _ => panic!("object expected"),
        }
    }

    fn rules() -> HashMap<String, Rule> {
        let mut map = HashMap::new();
        map.insert(
            "save".into(),
            Rule {
                role: "button".into(),
                subrole: None,
                allowed: BTreeSet::from(["click".to_owned()]),
            },
        );
        map.insert(
            "name".into(),
            Rule {
                role: "AXTextField".into(),
                subrole: Some("AXSearchField".into()),
                allowed: BTreeSet::from(["fill".to_owned(), "click".to_owned()]),
            },
        );
        map
    }

    fn node<'a>(identifier: &'a str, raw_role: &'a str) -> NodeFacts<'a> {
        NodeFacts {
            identifier,
            raw_role,
            subrole: "",
            name: "Label",
            sensitive: false,
            enabled: true,
        }
    }

    fn code(result: Outcome<()>) -> &'static str {
        result.unwrap_err().code
    }

    #[test]
    fn expected_revision_must_be_a_matching_non_boolean_number() {
        for value in [json!(3), json!(3.0)] {
            assert!(check_expected_revision(&request(json!({"expected_revision": value})), 3).is_ok());
        }
        for value in [json!(4), json!(true), json!("3"), json!(null)] {
            let bad = request(json!({"expected_revision": value}));
            assert_eq!(code(check_expected_revision(&bad, 3)), "E_STALE_STATE");
        }
        assert_eq!(code(check_expected_revision(&request(json!({})), 0)), "E_STALE_STATE");
    }

    #[test]
    fn approval_is_a_literal_true_accepted_only_by_the_ask_tier() {
        assert!(!parse_approval(&request(json!({})), false).unwrap());
        assert!(!parse_approval(&request(json!({})), true).unwrap());
        assert!(parse_approval(&request(json!({"approved": true})), true).unwrap());
        for value in [json!(true), json!(false), json!(1), json!("true"), json!(null)] {
            let ask = parse_approval(&request(json!({"approved": value.clone()})), false);
            assert_eq!(ask.unwrap_err().code, "E_INVALID_ARGUMENT");
        }
        for value in [json!(false), json!(1), json!("true"), json!(null)] {
            let ask = parse_approval(&request(json!({"approved": value})), true);
            assert_eq!(ask.unwrap_err().code, "E_INVALID_ARGUMENT");
        }
    }

    fn tier(ask: bool, rules: &HashMap<String, Rule>) -> ActPolicy<'_> {
        ActPolicy {
            allow_all: false,
            tier: true,
            ask,
            rules,
        }
    }

    #[test]
    fn tier_refuses_sensitive_controls_even_when_approved() {
        let empty = HashMap::new();
        let mut facts = node("x", "AXTextField");
        facts.sensitive = true;
        for approved in [false, true] {
            let result = authorize(&tier(true, &empty), &facts, "fill", approved, 1);
            assert_eq!(code(result), "E_PRIVACY_BLOCKED");
        }
    }

    #[test]
    fn tier_requires_approval_for_consequential_names_and_identifiers_except_scroll() {
        let empty = HashMap::new();
        let mut facts = node("btnDelete", "AXButton");
        assert_eq!(
            code(authorize(&tier(false, &empty), &facts, "click", false, 1)),
            "E_APPROVAL_REQUIRED"
        );
        assert!(authorize(&tier(true, &empty), &facts, "click", true, 1).is_ok());
        assert!(authorize(&tier(true, &empty), &facts, "scroll", false, 1).is_ok());
        facts.identifier = "plain";
        facts.name = "Submit Form";
        assert_eq!(
            code(authorize(&tier(true, &empty), &facts, "click", false, 1)),
            "E_APPROVAL_REQUIRED"
        );
        facts.name = "Fixture button";
        assert!(authorize(&tier(true, &empty), &facts, "click", false, 1).is_ok());
    }

    #[test]
    fn tier_still_requires_an_enabled_control() {
        let empty = HashMap::new();
        let mut facts = node("x", "AXButton");
        facts.enabled = false;
        assert_eq!(code(authorize(&tier(true, &empty), &facts, "click", true, 1)), "E_POLICY_DENIED");
    }

    #[test]
    fn allow_all_skips_every_gate_except_the_enabled_check() {
        let empty = HashMap::new();
        let policy = ActPolicy {
            allow_all: true,
            tier: false,
            ask: false,
            rules: &empty,
        };
        let mut facts = node("btnDelete", "AXButton");
        facts.sensitive = true;
        assert!(authorize(&policy, &facts, "click", false, 5).is_ok());
        facts.enabled = false;
        assert_eq!(code(authorize(&policy, &facts, "click", false, 1)), "E_POLICY_DENIED");
        // allow-all wins over a tier flag.
        let both = ActPolicy {
            allow_all: true,
            tier: true,
            ask: false,
            rules: &empty,
        };
        let mut sensitive = node("x", "AXTextField");
        sensitive.sensitive = true;
        assert!(authorize(&both, &sensitive, "fill", false, 1).is_ok());
    }

    #[test]
    fn allowlist_requires_identifier_action_role_and_optional_subrole() {
        let rules = rules();
        let policy = ActPolicy {
            allow_all: false,
            tier: false,
            ask: false,
            rules: &rules,
        };
        // Role can match the raw role or its normalized public name.
        assert!(authorize(&policy, &node("save", "AXButton"), "click", false, 1).is_ok());
        assert_eq!(code(authorize(&policy, &node("missing", "AXButton"), "click", false, 1)), "E_POLICY_DENIED");
        assert_eq!(code(authorize(&policy, &node("save", "AXButton"), "fill", false, 1)), "E_POLICY_DENIED");
        assert_eq!(code(authorize(&policy, &node("save", "AXCheckBox"), "click", false, 1)), "E_POLICY_DENIED");
        let mut field = node("name", "AXTextField");
        assert_eq!(code(authorize(&policy, &field, "fill", false, 1)), "E_POLICY_DENIED");
        field.subrole = "AXSearchField";
        assert!(authorize(&policy, &field, "fill", false, 1).is_ok());
    }

    #[test]
    fn allowlist_identifier_lookup_uses_canonical_equivalence() {
        let mut rules = HashMap::new();
        rules.insert(
            nfc("caf\u{e9}"),
            Rule {
                role: "AXButton".to_owned(),
                subrole: None,
                allowed: ["click".to_owned()].into_iter().collect(),
            },
        );
        let policy = ActPolicy {
            allow_all: false,
            tier: false,
            ask: false,
            rules: &rules,
        };
        assert!(authorize(&policy, &node("cafe\u{301}", "AXButton"), "click", false, 1).is_ok());
    }

    #[test]
    fn allowlist_needs_a_unique_non_sensitive_enabled_control() {
        let rules = rules();
        let policy = ActPolicy {
            allow_all: false,
            tier: false,
            ask: false,
            rules: &rules,
        };
        let facts = node("save", "AXButton");
        assert_eq!(code(authorize(&policy, &facts, "click", false, 2)), "E_POLICY_DENIED");
        assert_eq!(code(authorize(&policy, &facts, "click", false, 0)), "E_POLICY_DENIED");
        let mut sensitive = node("save", "AXButton");
        sensitive.sensitive = true;
        assert_eq!(code(authorize(&policy, &sensitive, "click", false, 1)), "E_POLICY_DENIED");
        let mut disabled = node("save", "AXButton");
        disabled.enabled = false;
        assert_eq!(code(authorize(&policy, &disabled, "click", false, 1)), "E_POLICY_DENIED");
        // The allowlist never consults the approval flag or the consequential vocabulary.
        let mut delete = node("save", "AXButton");
        delete.name = "Delete";
        assert!(authorize(&policy, &delete, "click", false, 1).is_ok());
    }

    #[test]
    fn plans_follow_the_per_action_argument_contract() {
        let fill = request(json!({"value": "abc"}));
        assert_eq!(plan_action("fill", "AXTextArea", &fill).unwrap(), Plan::Fill("abc".into()));
        for bad in [
            plan_action("fill", "AXButton", &fill),
            plan_action("fill", "AXTextField", &request(json!({}))),
            plan_action("fill", "AXTextField", &request(json!({"value": 5}))),
            plan_action("fill", "AXTextField", &request(json!({"value": "a\u{0}b"}))),
            plan_action("fill", "AXTextField", &request(json!({"value": "x".repeat(4097)}))),
        ] {
            assert_eq!(bad.unwrap_err().code, "E_UNSUPPORTED_ACTION");
        }
        assert!(plan_action("fill", "AXTextField", &request(json!({"value": "x".repeat(4096)}))).is_ok());
        assert!(plan_action("fill", "AXTextField", &request(json!({"value": ""}))).is_ok());

        assert_eq!(plan_action("click", "AXButton", &request(json!({}))).unwrap(), Plan::Click);
        assert!(plan_action("click", "AXCheckBox", &request(json!({}))).is_err());

        let check = request(json!({"checked": false}));
        assert_eq!(plan_action("check", "AXCheckBox", &check).unwrap(), Plan::Check(false));
        for bad in [
            plan_action("check", "AXButton", &check),
            plan_action("check", "AXCheckBox", &request(json!({"checked": 1}))),
            plan_action("check", "AXCheckBox", &request(json!({}))),
        ] {
            assert_eq!(bad.unwrap_err().code, "E_UNSUPPORTED_ACTION");
        }

        assert_eq!(plan_action("select", "AXRow", &request(json!({}))).unwrap(), Plan::Select);
        assert_eq!(plan_action("select", "AXCell", &request(json!({}))).unwrap(), Plan::Select);
        assert!(plan_action("select", "AXList", &request(json!({}))).is_err());

        let up = request(json!({"direction": "up"}));
        assert_eq!(plan_action("scroll", "AXScrollBar", &up).unwrap(), Plan::Scroll { up: true });
        assert_eq!(
            plan_action("scroll", "AXScrollBar", &request(json!({"direction": "down"}))).unwrap(),
            Plan::Scroll { up: false }
        );
        assert!(plan_action("scroll", "AXScrollBar", &request(json!({"direction": "left"}))).is_err());
        assert!(plan_action("scroll", "AXScrollArea", &up).is_err());
        assert_eq!(
            plan_action("drag", "AXButton", &request(json!({}))).unwrap_err().code,
            "E_UNSUPPORTED_ACTION"
        );
    }
}
